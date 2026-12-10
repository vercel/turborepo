//! Internal setup adapters. Shared OS/architecture values live in
//! `turborepo-platform`; vendor artifact policy lives in each adapter.

pub mod activation;
pub mod artifact_provision;
pub mod bun_provision;
pub mod bundled_npm;
pub mod cargo_prefetch;
pub mod ephemeral_reconcile;
pub mod execution_identity;
pub mod git;
pub mod go_discovery;
pub mod go_prefetch;
pub mod go_provision;
pub mod go_resolution;
pub mod js_install;
pub mod js_resolution;
pub mod lock;
pub mod mirror;
pub mod native_baseline;
pub mod native_resolution;
pub mod node;
pub mod node_discovery;
pub mod node_metadata;
pub mod node_provision;
pub mod node_resolution;
pub mod npm_provision;
pub mod package_manager;
pub mod pep440;
pub mod python_discovery;
pub mod python_provision;
pub mod python_resolution;
mod registry_provision;
pub mod pnpm_provision {
    pub use crate::registry_provision::{
        Error, PnpmPlan, PreparedRegistry as PreparedPnpm, RegistryTransport as PnpmTransport,
    };
}
pub mod registry_metadata;
pub mod registry_resolution;
pub mod rust_discovery;
pub mod rust_metadata;
pub mod rust_provision;
pub mod rust_resolution;
pub mod rustup;
pub mod rustup_provision;
pub mod source_policy;
mod staging;
pub mod uv;
pub mod uv_discovery;
pub mod uv_metadata;
pub mod uv_provision;
pub mod uv_resolution;
pub mod uv_sync;
pub mod version_managers;
pub mod version_request;
pub mod writer_storage;
pub mod yarn_provision;

#[cfg(test)]
mod test_store;

/// Locked artifact preparation policy; never changes resolution or health
/// evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preparation {
    IfNeeded,
    Fresh,
}

pub use node::{NodeArtifact, NodeArtifactError};
pub use node_discovery::{
    NodeDiscoveryError, NodeRelease, NodeRequirements, NodeSource, ResolvedNode,
};
#[cfg(feature = "test-support")]
pub use source_policy::test_support;
pub use version_request::{VersionRequest, VersionRequestError};

/// Retry executing a freshly written binary when Linux transiently returns
/// `ETXTBSY` (`ExecutableFileBusy`) because another thread in the same process
/// forked while a writable file descriptor for that file was open.
pub fn retry_executable_busy<T>(mut run: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut attempts = 0u32;
    loop {
        match run() {
            Ok(value) => return Ok(value),
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 5 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(10 * u64::from(attempts)));
            }
            Err(err) => return Err(err),
        }
    }
}

#[cfg(test)]
mod retry_tests {
    use std::io;

    use super::retry_executable_busy;

    #[test]
    fn retries_transient_executable_file_busy_until_success() {
        let mut calls = 0u32;
        let result = retry_executable_busy(|| {
            calls += 1;
            if calls < 3 {
                Err(io::Error::new(
                    io::ErrorKind::ExecutableFileBusy,
                    "Text file busy",
                ))
            } else {
                Ok("ok")
            }
        })
        .unwrap();
        assert_eq!(result, "ok");
        assert_eq!(calls, 3);
    }

    #[test]
    fn stops_after_retry_budget_and_never_retries_other_errors() {
        let mut busy_calls = 0u32;
        let err = retry_executable_busy::<()>(|| {
            busy_calls += 1;
            Err(io::Error::new(
                io::ErrorKind::ExecutableFileBusy,
                "Text file busy",
            ))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ExecutableFileBusy);
        assert_eq!(busy_calls, 6);

        let mut other_calls = 0u32;
        let err = retry_executable_busy::<()>(|| {
            other_calls += 1;
            Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(other_calls, 1);
    }
}
