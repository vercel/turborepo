use std::{io, sync::Arc, time::Duration};

use portable_pty::{Child as PtyChild, ChildKiller, MasterPty as PtyController, native_pty_system};
use tokio::{
    process::Child as TokioChild,
    sync::{mpsc, watch},
};
use tracing::debug;

#[cfg(unix)]
use super::process_scope::TargetIdentity;
use super::{
    ChildCommand, ChildExit, ChildIO, ChildInput, ChildOutput, process_scope::ProcessScope,
};
use crate::{Command, PtySize};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

const PROCESS_TREE_DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(10);

pub(super) struct ChildHandle {
    pid: Option<u32>,
    imp: ChildHandleImpl,
    scope: Box<dyn ProcessScope>,
}

enum ChildHandleImpl {
    Tokio(Option<tokio::process::Child>),
    Pty(PtyHandle),
}

struct PtyHandle {
    killer: Box<dyn ChildKiller + Send + Sync>,
    // Shared across wait futures so a cancelled wait can observe the exit
    // status that the blocking wait thread reported.
    exit_rx: watch::Receiver<PtyExit>,
}

#[derive(Debug, Clone)]
enum PtyExit {
    Waiting,
    Exited(Option<i32>),
    Failed(Arc<io::Error>),
}

impl PtyHandle {
    fn new(mut child: Box<dyn PtyChild + Send + Sync>) -> io::Result<Self> {
        let killer = child.clone_killer();
        let (exit_tx, exit_rx) = watch::channel(PtyExit::Waiting);
        let (child_tx, child_rx) =
            std::sync::mpsc::sync_channel::<Box<dyn PtyChild + Send + Sync>>(1);
        let spawned = std::thread::Builder::new()
            .name("turbo-pty-wait".to_string())
            .spawn(move || {
                let Ok(mut child) = child_rx.recv() else {
                    return;
                };
                let exit = match child.wait() {
                    Ok(status) => PtyExit::Exited(pty_exit_code(status)),
                    Err(err) => PtyExit::Failed(Arc::new(err)),
                };
                let _ = exit_tx.send(exit);
            });

        match spawned {
            Ok(_) => {
                if let Err(std::sync::mpsc::SendError(mut child)) = child_tx.send(child) {
                    stop_child(&mut child);
                    return Err(io::Error::other(
                        "PTY wait thread stopped before receiving the child",
                    ));
                }
            }
            Err(err) => {
                stop_child(&mut child);
                return Err(err);
            }
        }

        Ok(Self { killer, exit_rx })
    }

    async fn wait(&mut self) -> io::Result<Option<i32>> {
        loop {
            {
                let exit = self.exit_rx.borrow_and_update();
                match &*exit {
                    PtyExit::Waiting => {}
                    PtyExit::Exited(code) => return Ok(*code),
                    PtyExit::Failed(err) => {
                        return Err(io::Error::new(err.kind(), err.to_string()));
                    }
                }
            }

            if self.exit_rx.changed().await.is_err() {
                return Err(io::Error::other(
                    "PTY wait thread stopped before reporting an exit",
                ));
            }
        }
    }
}

/// Stop and reap a child whose wait thread could not be started.
fn stop_child(child: &mut Box<dyn PtyChild + Send + Sync>) {
    let _ = child.kill();
    let _ = child.wait();
}

fn pty_exit_code(status: portable_pty::ExitStatus) -> Option<i32> {
    // portable_pty maps the status of being killed by a signal to a 1 exit
    // code. The only way to tell whether the task exited normally with exit
    // code 1 or got killed by a signal is the status text, which includes the
    // signal name.
    if status.exit_code() == 1 && status.to_string().contains("Terminated by") {
        None
    } else {
        // This is safe as the portable_pty::ExitStatus's exit code is just
        // converted from a i32 to an u32 before we get it
        Some(status.exit_code() as i32)
    }
}

/// What a graceful wait is stopping once a `Kill` command or the deadline ends
/// it.
#[derive(Debug, Clone, Copy)]
pub(super) enum StopTarget {
    Child,
    Scope,
}

impl StopTarget {
    fn description(self) -> &'static str {
        match self {
            Self::Child => "child",
            Self::Scope => "process scope",
        }
    }
}

impl ChildHandle {
    pub(super) fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub(super) fn interrupt_process_scope(&mut self) {
        self.scope.interrupt();
    }

    pub(super) fn interrupt_scope_survivors(&mut self) {
        self.scope.interrupt_survivors();
    }

    /// Wait for the next event that decides how a graceful wait ends.
    ///
    /// `Some` reports the wait as stopped: the direct child exited on its own
    /// (`Interrupted`, or `Failed` when the wait itself errored), or a `Kill`
    /// command or the deadline stopped `target` (`Killed`, or `Failed` when
    /// killing the direct child errored). `None` means the wait carries on,
    /// because the command was a `Shutdown` or a `Resize`, the command channel
    /// closed, or a drain poll tick found `target` still running.
    pub(super) async fn next_stop(
        &mut self,
        target: StopTarget,
        command_rx: &mut mpsc::UnboundedReceiver<ChildCommand>,
        command_rx_open: &mut bool,
        deadline: Option<tokio::time::Instant>,
    ) -> Option<ChildExit> {
        tokio::select! {
            exit = self.wait_for_target(target) => exit,
            command = command_rx.recv(), if *command_rx_open => match command {
                Some(ChildCommand::Kill) => {
                    debug!(
                        "graceful shutdown interrupted, killing {}",
                        target.description()
                    );
                    Some(self.kill_target(target).await)
                }
                Some(ChildCommand::Shutdown(_) | ChildCommand::Resize(_)) => None,
                None => {
                    *command_rx_open = false;
                    None
                }
            },
            _ = deadline_elapsed(deadline) => {
                debug!(
                    "graceful shutdown timed out, killing {}",
                    target.description()
                );
                Some(self.kill_target(target).await)
            }
        }
    }

    /// Wait for the next thing that ends the wait on its own: the direct child
    /// exiting, or one poll tick while a drain target keeps running.
    async fn wait_for_target(&mut self, target: StopTarget) -> Option<ChildExit> {
        match target {
            StopTarget::Child => Some(match self.wait().await {
                Ok(_exit_code) => ChildExit::Interrupted,
                Err(_) => ChildExit::Failed,
            }),
            StopTarget::Scope => {
                tokio::time::sleep(PROCESS_TREE_DRAIN_POLL_INTERVAL).await;
                None
            }
        }
    }

    async fn kill_target(&mut self, target: StopTarget) -> ChildExit {
        match target {
            StopTarget::Child => match self.kill().await {
                Ok(_) => ChildExit::Killed,
                Err(_) => ChildExit::Failed,
            },
            StopTarget::Scope => {
                self.scope.kill();
                ChildExit::Killed
            }
        }
    }

    pub(super) async fn wait_for_process_scope_exit(
        &mut self,
        deadline: Option<tokio::time::Instant>,
        command_rx: &mut mpsc::UnboundedReceiver<ChildCommand>,
        command_rx_open: &mut bool,
    ) -> ChildExit {
        while !self.scope.is_drained() {
            if let Some(exit) = self
                .next_stop(StopTarget::Scope, command_rx, command_rx_open, deadline)
                .await
            {
                return exit;
            }
        }

        ChildExit::Interrupted
    }

    /// Perform a `wait` syscall on the child until it exits
    pub(super) async fn wait(&mut self) -> io::Result<Option<i32>> {
        match &mut self.imp {
            ChildHandleImpl::Tokio(child) => {
                let result = match child {
                    Some(child) => child.wait().await.map(|status| status.code()),
                    None => Ok(None),
                };

                #[cfg(windows)]
                if result.is_ok() {
                    // Drop the process handle before querying the Job Object so
                    // the exited direct child is not counted during tree drain.
                    child.take();
                }

                result
            }
            ChildHandleImpl::Pty(pty) => pty.wait().await,
        }
    }

    pub(super) async fn kill(&mut self) -> io::Result<()> {
        self.scope.kill();

        match &mut self.imp {
            ChildHandleImpl::Tokio(Some(child)) => child.kill().await,
            ChildHandleImpl::Tokio(None) => Ok(()),
            ChildHandleImpl::Pty(pty) => {
                let mut killer = pty.killer.clone_killer();
                match tokio::task::spawn_blocking(move || killer.kill()).await {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(err)) if process_already_exited(&err) => Ok(()),
                    Ok(Err(err)) => Err(err),
                    Err(err) => Err(io::Error::other(format!("pty kill task failed: {err}"))),
                }
            }
        }
    }
}

struct PtyProcess {
    controller: Box<dyn PtyController + Send>,
    child: Box<dyn PtyChild + Send + Sync>,
    pid: Option<u32>,
}

struct PtyIo {
    stdin: Option<Box<dyn io::Write + Send>>,
    output: Option<ChildOutput>,
}

fn spawn_pty_process(
    command: Command,
    size: PtySize,
    configure_controller: impl FnOnce(&(dyn PtyController + Send)),
) -> io::Result<PtyProcess> {
    let command = portable_pty::CommandBuilder::from(command);
    let pty_system = native_pty_system();
    let size = portable_pty::PtySize::from(size);
    let pair = pty_system
        .openpty(size)
        .map_err(|err| match err.downcast() {
            Ok(err) => err,
            Err(err) => io::Error::other(err),
        })?;

    let controller = pair.master;
    let receiver = pair.slave;

    configure_controller(controller.as_ref());

    let child = receiver
        .spawn_command(command)
        .map_err(|err| match err.downcast() {
            Ok(err) => err,
            Err(err) => io::Error::other(err),
        })?;

    let pid = child.process_id();

    Ok(PtyProcess {
        controller,
        child,
        pid,
    })
}

fn take_pty_io(controller: &(dyn PtyController + Send)) -> PtyIo {
    let stdin = controller.take_writer().ok();
    let output = controller.try_clone_reader().ok().map(ChildOutput::Pty);
    PtyIo { stdin, output }
}

fn take_tokio_io(child: &mut TokioChild) -> io::Result<ChildIO> {
    let stdin = child.stdin.take().map(ChildInput::Std);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("child process must be started with piped stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("child process must be started with piped stderr"))?;
    Ok(ChildIO {
        stdin,
        output: Some(ChildOutput::Std { stdout, stderr }),
    })
}

pub(super) struct SpawnResult {
    pub(super) handle: ChildHandle,
    pub(super) io: ChildIO,
    pub(super) controller: Option<Box<dyn PtyController + Send>>,
    #[cfg(unix)]
    pub(super) target_identity: Option<TargetIdentity>,
    #[cfg(windows)]
    pub(super) root_identity: Option<std::sync::Arc<crate::job_object::ProcessIdentity>>,
}

/// Wait for the deadline, or forever when the shutdown has none.
async fn deadline_elapsed(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// The blocking wait reaps the PTY child as soon as it exits, so a kill that
/// races an exit can find no process left to signal.
fn process_already_exited(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}
