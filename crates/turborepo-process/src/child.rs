//! `child`
//!
//! This module contains the code for spawning a child process and managing it.
//! It is responsible for forwarding signals to the child process, and closing
//! the child process when the manager is closed.
//!
//! The child process is spawned using the `shared_child` crate, which provides
//! a cross platform interface for spawning and managing child processes.
//!
//! Children can be closed in a few ways, either through killing, or more
//! gracefully by coupling a signal and a timeout.
//!
//! This loosely follows the actor model, where the child process is an actor
//! that is spawned and managed by the manager. The manager is responsible for
//! running these processes to completion, forwarding signals, and closing
//! them when the manager is closed.

#[path = "child/io.rs"]
mod child_io;
pub(crate) mod handle;
pub(crate) mod process_scope;
mod shutdown;
mod state;
#[cfg(test)]
mod test;
#[cfg(test)]
mod test_guard;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use tokio::sync::watch;
use tracing::{debug, trace};

#[cfg(unix)]
use self::process_scope::{TargetIdentity, process_group_matches_identity, signal_process_group};
#[cfg(test)]
use self::test_guard::PtyTestGuard;
pub use self::{child_io::ChildStdin, shutdown::ChildExit};
use self::{
    child_io::{ChildIO, ChildInput, ChildOutput},
    handle::{ChildHandle, SpawnResult},
    state::{ChildCommandChannel, run_child_lifecycle, should_cleanup_process_scope_after_exit},
};
pub(crate) use self::{
    child_io::{
        ChildTransport, StdioSetup, TargetPlatform, closing_stdin_ends_process,
        should_expose_pty_stdin, stdio_setup,
    },
    shutdown::ShutdownStyle,
};
#[cfg(test)]
pub(crate) use self::{
    handle::PROCESS_TREE_DRAIN_POLL_INTERVAL,
    state::{LifecycleHandle, PtyResizer, WaitOutcome},
};
use super::{Command, PtySize};

/// A child process that can be interacted with asynchronously.
///
/// This is a wrapper around the `tokio::process::Child` struct, which provides
/// a cross platform interface for spawning and managing child processes.
#[derive(Clone, Debug)]
pub struct Child {
    pid: Option<u32>,
    #[cfg(unix)]
    target_identity: Option<TargetIdentity>,
    #[cfg(windows)]
    root_identity: Option<Arc<super::job_object::ProcessIdentity>>,
    command_channel: ChildCommandChannel,
    exit_channel: watch::Receiver<Option<ChildExit>>,
    stdin: Arc<Mutex<Option<ChildInput>>>,
    output: Arc<Mutex<Option<ChildOutput>>>,
    label: String,
    shutdown_style: ShutdownStyle,
    /// Flag indicating this child is being stopped as part of a shutdown of the
    /// ProcessManager, rather than individually stopped.
    closing: Arc<AtomicBool>,
    #[cfg(test)]
    _pty_test_guard: Option<Arc<PtyTestGuard>>,
}

impl Child {
    /// Start a child process, returning a handle that can be used to interact
    /// with it. The command will be started immediately.
    #[tracing::instrument(skip(command), fields(command = command.label()))]
    pub fn spawn(
        command: Command,
        shutdown_style: ShutdownStyle,
        pty_size: Option<PtySize>,
    ) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            Self::spawn_with_termios(command, shutdown_style, pty_size, None)
        }
        #[cfg(not(unix))]
        {
            Self::spawn_inner(command, shutdown_style, pty_size, false)
        }
    }

    #[cfg(unix)]
    pub(crate) fn spawn_with_termios(
        command: Command,
        shutdown_style: ShutdownStyle,
        pty_size: Option<PtySize>,
        pty_termios: Option<libc::termios>,
    ) -> std::io::Result<Self> {
        Self::spawn_inner(command, shutdown_style, pty_size, pty_termios, false)
    }

    #[cfg(not(unix))]
    pub(crate) fn spawn_with_wrapper(
        command: Command,
        shutdown_style: ShutdownStyle,
        pty_size: Option<PtySize>,
        wrapper_ctrl_c: bool,
    ) -> std::io::Result<Self> {
        Self::spawn_inner(command, shutdown_style, pty_size, wrapper_ctrl_c)
    }

    fn spawn_inner(
        command: Command,
        shutdown_style: ShutdownStyle,
        pty_size: Option<PtySize>,
        #[cfg(unix)] pty_termios: Option<libc::termios>,
        wrapper_ctrl_c: bool,
    ) -> std::io::Result<Self> {
        let label = command.label();
        #[cfg(test)]
        let pty_test_guard = pty_size.map(|_| Arc::new(PtyTestGuard::acquire()));
        let SpawnResult {
            handle: child,
            io: ChildIO { stdin, output },
            controller,
            #[cfg(unix)]
            target_identity,
            #[cfg(windows)]
            root_identity,
        } = if let Some(size) = pty_size {
            #[cfg(unix)]
            {
                ChildHandle::spawn_pty(command, size, pty_termios, false)
            }
            #[cfg(not(unix))]
            {
                ChildHandle::spawn_pty(command, size, wrapper_ctrl_c)
            }
        } else {
            ChildHandle::spawn_normal(command, wrapper_ctrl_c)
        }?;

        let pid = child.pid();

        Ok(Self::from_lifecycle_parts(
            pid,
            #[cfg(unix)]
            target_identity,
            #[cfg(windows)]
            root_identity,
            stdin,
            output,
            label,
            shutdown_style,
            child,
            controller,
            #[cfg(test)]
            pty_test_guard,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn from_lifecycle_parts<H: state::LifecycleHandle, R: state::PtyResizer>(
        pid: Option<u32>,
        #[cfg(unix)] target_identity: Option<TargetIdentity>,
        #[cfg(windows)] root_identity: Option<Arc<super::job_object::ProcessIdentity>>,
        stdin: Option<ChildInput>,
        output: Option<ChildOutput>,
        label: String,
        shutdown_style: ShutdownStyle,
        child: H,
        controller: Option<R>,
        #[cfg(test)] pty_test_guard: Option<Arc<PtyTestGuard>>,
    ) -> Self {
        let (command_tx, command_rx) = ChildCommandChannel::new();
        let (exit_tx, exit_rx) = watch::channel(None);

        let _task = tokio::spawn(run_child_lifecycle(
            shutdown_style,
            command_rx,
            exit_tx,
            child,
            controller,
        ));

        Self {
            pid,
            #[cfg(unix)]
            target_identity,
            #[cfg(windows)]
            root_identity,
            command_channel: command_tx,
            exit_channel: exit_rx,
            stdin: Arc::new(Mutex::new(stdin)),
            output: Arc::new(Mutex::new(output)),
            label,
            shutdown_style,
            closing: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            _pty_test_guard: pty_test_guard,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_test_handle<H: state::LifecycleHandle, R: state::PtyResizer>(
        label: impl Into<String>,
        shutdown_style: ShutdownStyle,
        handle: H,
        controller: Option<R>,
    ) -> Self {
        let pid = handle.pid();
        Self::from_lifecycle_parts(
            pid,
            #[cfg(unix)]
            None,
            #[cfg(windows)]
            None,
            None,
            None,
            label.into(),
            shutdown_style,
            handle,
            controller,
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn exit_receiver(&self) -> watch::Receiver<Option<ChildExit>> {
        self.exit_channel.clone()
    }

    /// Wait for the `Child` to exit, returning the exit code.
    pub async fn wait(&mut self) -> Option<ChildExit> {
        trace!("watching exit channel of {}", self.label);
        match self.exit_channel.changed().await {
            Ok(()) => trace!("exit channel was updated"),
            Err(_) => trace!("exit channel sender was dropped"),
        }
        *self.exit_channel.borrow()
    }

    /// Perform a graceful shutdown of the `Child` process.
    pub async fn stop(&mut self) -> Option<ChildExit> {
        self.shutdown(self.shutdown_style).await
    }

    pub async fn shutdown(&mut self, shutdown_style: ShutdownStyle) -> Option<ChildExit> {
        self.command_channel.shutdown(shutdown_style).ok();
        self.wait().await
    }

    /// Kill the `Child` process immediately.
    pub async fn kill(&mut self) -> Option<ChildExit> {
        self.command_channel.kill().ok();
        self.wait().await
    }

    /// Resize the child's PTY if it was spawned with one.
    pub fn resize(&self, rows: u16, cols: u16) {
        self.command_channel.resize(PtySize::new(rows, cols)).ok();
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    #[cfg(unix)]
    fn cleanup_process_scope_after_success(&self) {
        let Some(identity) = self.target_identity else {
            return;
        };

        let Some(pid) = self.pid else {
            return;
        };

        if process_group_matches_identity(pid as libc::pid_t, identity) {
            debug!(
                "cleaning up remaining process group after successful task: {}",
                identity.process_group_id
            );
            signal_process_group(identity.process_group_id, libc::SIGKILL);
        }
    }

    #[cfg(windows)]
    fn cleanup_process_scope_after_success(&self) {
        let Some(identity) = &self.root_identity else {
            return;
        };

        if let Err(err) = super::job_object::terminate_descendant_processes(identity) {
            debug!(
                "failed to clean up descendants after successful task {:?}: {err}",
                self.pid
            );
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn cleanup_process_scope_after_success(&self) {}

    fn cleanup_if_successful(&self, status: Option<ChildExit>) {
        if should_cleanup_process_scope_after_exit(status) {
            self.cleanup_process_scope_after_success();
        }
    }

    pub(crate) fn has_exited(&self) -> bool {
        self.exit_channel.borrow().is_some()
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    /// Mark this child as being stopped as part of a ProcessManager shutdown
    pub fn set_closing(&self) {
        self.closing.store(true, Ordering::Release);
    }

    /// Check if this child was stopped as part of a ProcessManager shutdown
    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }
}
