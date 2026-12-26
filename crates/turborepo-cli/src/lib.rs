//! Command-line interface and command dispatch for Turborepo.

#![recursion_limit = "256"]
// miette's derive macro causes false positives for this lint
#![allow(unused_assignments)]
#![deny(clippy::all)]
// Clippy's needless mut lint is buggy: https://github.com/rust-lang/rust-clippy/issues/11299
#![allow(clippy::needless_pass_by_ref_mut)]
// Command dispatch returns shared structured errors through 63 production
// functions; keep error layouts stable until a separate API/performance review.
#![allow(clippy::result_large_err)]

mod capabilities;
mod cli;
mod commands;
mod config;
pub mod devtools;
mod env;
#[cfg(feature = "heap-dhat")]
mod heap_profile;
mod invocation;

mod panic_handler;
pub mod process_exit;
mod shim;
/// Cross-crate fixtures only; never reachable from a CLI flag or environment.
#[cfg(feature = "test-support")]
pub mod test_support {
    pub use crate::commands::setup::{
        RecordedInstallation, frozen_tools_for_tests, install_tools_for_tests,
        recorded_installation_for_tests, setup_for_tests,
    };

    /// Resolves a `turbo run` invocation the way the CLI does and returns the
    /// input a [`turborepo_run::builder::RunBuilder`] takes, including the
    /// managed tool selection the run command applies.
    ///
    /// `args` is a full argument line, program name first, as
    /// `Args::parse_args` takes it. The run reads `repo_root` as its
    /// repository root.
    pub fn run_builder_input_for_tests(
        args: &[std::ffi::OsString],
        repo_root: &std::path::Path,
        color: bool,
        env: &crate::Env,
    ) -> Result<turborepo_run::RunBuilderInput, String> {
        let args = crate::Args::parse_args(args.to_vec()).map_err(|error| error.to_string())?;
        let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(repo_root)
            .map_err(|error| error.to_string())?;
        let ctx = crate::commands::RunCtx::new(
            &args,
            repo_root,
            crate::get_version(),
            turborepo_style::ColorConfig::new(color),
            env,
        )
        .map_err(|error| error.to_string())?;
        ctx.managed_builder_input()
            .map_err(|error| error.to_string())
    }
}

// Re-export daemon types from the new crate location
pub use turborepo_daemon::{
    DaemonClient, DaemonConnector, DaemonConnectorError, DaemonError, Paths as DaemonPaths,
};
pub use turborepo_query_api::QueryServer;

pub use crate::{cli::Args, env::Env, invocation::Invocation, panic_handler::panic_handler};

#[cfg(feature = "heap-dhat")]
pub fn finish_heap_profile() {
    heap_profile::finish_global();
}

#[cfg(not(feature = "heap-dhat"))]
pub fn finish_heap_profile() {}

pub fn get_version() -> &'static str {
    turborepo_build_info::TurboState::version()
}

/// Main entry point for the turborepo CLI.
///
/// `query_server` provides the GraphQL query execution layer. When `None`,
/// the `turbo query` command returns an error. Pass `Some(...)` with a
/// [`QueryServer`] implementation to enable the full query subsystem.
///
/// `invocation` is the one scan of the command line the binary made before
/// calling this function.
pub fn main(
    query_server: Option<std::sync::Arc<dyn turborepo_query_api::QueryServer>>,
    invocation: Invocation<'_>,
) -> Result<i32, shim::Error> {
    let args = invocation.args();
    if let Some(code) = capabilities::run_query(args) {
        return Ok(code);
    }
    // Generated shell scripts ask for candidates before normal CLI/shim parsing.
    let words = args.get(1..).unwrap_or_default();
    // The global shim prefixes requests handed to a repository-local binary.
    let completion_words = match words {
        [flag, rest @ ..] if flag == "--skip-infer" => rest,
        _ => words,
    };
    if let Some(answer) = Args::completion_request(completion_words) {
        return Ok(i32::from(
            turborepo_stdio::deliver(answer.as_bytes()).is_err(),
        ));
    }
    raise_open_file_limit();
    shim::run(query_server, &Env::capture(), invocation)
}

/// Raise the process's soft `RLIMIT_NOFILE` to its hard limit.
///
/// Task execution costs several descriptors per live child (pipes or pty),
/// and default concurrency is ten times the core count, so a large run
/// needs hundreds of descriptors at once. macOS defaults the soft limit to
/// 256, which `turbo run` on a many-core machine exhausts at the first
/// spawn burst (`Too many open files`). Raising the soft limit at startup
/// is the same remedy Node.js and the Go runtime apply.
#[cfg(unix)]
fn raise_open_file_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit/setrlimit are passed a valid, initialized rlimit.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 || limit.rlim_cur >= limit.rlim_max
        {
            return;
        }
        let mut raised = limit;
        // Clamp below the hard limit: tools spawned by tasks may iterate
        // file descriptors up to the soft limit (the classic `closefrom`
        // loop), which a million-entry table makes pathological. 65536
        // covers any realistic spawn burst.
        raised.rlim_cur = limit.rlim_max.min(65536);
        if libc::setrlimit(libc::RLIMIT_NOFILE, &raised) != 0 {
            // macOS reports RLIM_INFINITY as the hard limit but rejects
            // raising the soft limit past `kern.maxfilesperproc`; its
            // documented ceiling for unprivileged processes is OPEN_MAX
            // (10240).
            raised.rlim_cur = limit.rlim_max.min(10240);
            let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &raised);
        }
    }
}

#[cfg(not(unix))]
fn raise_open_file_limit() {
    // Windows has no RLIMIT_NOFILE equivalent; handle limits are already
    // in the tens of thousands.
}

#[cfg(all(feature = "native-tls", feature = "rustls-tls"))]
compile_error!("You can't enable both the `native-tls` and `rustls-tls` feature.");

#[cfg(all(not(feature = "native-tls"), not(feature = "rustls-tls")))]
compile_error!("You have to enable one of the TLS features: `native-tls` or `rustls-tls`");
