use std::{io, time::Duration};

use portable_pty::{Child as PtyChild, MasterPty as PtyController, native_pty_system};
use tokio::{process::Command as TokioCommand, sync::mpsc};
use tracing::debug;

use super::process_scope::ProcessScope;
#[cfg(unix)]
use super::process_scope::{
    ProcessGroupScope, PtyProcessScope, TargetIdentity, capture_target_identity,
};
#[cfg(windows)]
use super::process_scope::{
    SharedPtyInput, SharedPtyWriter, WindowsInterrupt, WindowsProcessScope,
};
use super::{ChildCommand, ChildExit, ChildIO, ChildInput, ChildOutput};
use crate::{Command, PtySize};

const CHILD_POLL_INTERVAL: Duration = Duration::from_micros(50);
const PROCESS_TREE_DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(10);

pub(super) struct ChildHandle {
    pid: Option<u32>,
    imp: ChildHandleImpl,
    scope: Box<dyn ProcessScope>,
}

enum ChildHandleImpl {
    Tokio(Option<tokio::process::Child>),
    Pty(Box<dyn PtyChild + Send + Sync>),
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
    #[tracing::instrument(skip(command))]
    pub(super) fn spawn_normal(command: Command, wrapper_ctrl_c: bool) -> io::Result<SpawnResult> {
        #[cfg(not(windows))]
        let _ = wrapper_ctrl_c;
        #[cfg(windows)]
        let command_for_fallback = command.clone();

        let mut command = std::process::Command::from(command);

        // Create a new process group so we can send signals (e.g. SIGINT) to
        // the child and all of its descendants via kill(-pgid, sig).
        #[cfg(unix)]
        use std::os::unix::process::CommandExt as _;
        #[cfg(unix)]
        command.process_group(0);

        #[cfg(windows)]
        let job = match crate::job_object::JobObject::new() {
            Ok(job) => Some(job),
            Err(err) => {
                debug!("failed to create Windows JobObject: {err}");
                None
            }
        };

        #[cfg(windows)]
        use std::os::windows::process::CommandExt as _;

        #[cfg(windows)]
        if wrapper_ctrl_c {
            command.show_window(windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE as u16);
        }

        #[cfg(windows)]
        if job.is_some() {
            let mut creation_flags = windows_sys::Win32::System::Threading::CREATE_SUSPENDED
                | windows_sys::Win32::System::Threading::CREATE_BREAKAWAY_FROM_JOB;
            if wrapper_ctrl_c {
                creation_flags |= windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE
                    | windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
            }
            command.creation_flags(creation_flags);
        } else if wrapper_ctrl_c {
            command.creation_flags(
                windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE
                    | windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
            );
        }

        let mut command = TokioCommand::from(command);

        #[cfg(not(windows))]
        let mut child = command.spawn()?;

        #[cfg(windows)]
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) if job.is_some() => {
                debug!("failed to spawn child with job breakaway: {err}");
                let mut fallback_command = TokioCommand::from(command_for_fallback);
                let mut creation_flags = windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
                if wrapper_ctrl_c {
                    creation_flags |= windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE
                        | windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
                }
                if wrapper_ctrl_c {
                    fallback_command
                        .as_std_mut()
                        .show_window(windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE as u16);
                }
                fallback_command.creation_flags(creation_flags);
                fallback_command.spawn()?
            }
            Err(err) => return Err(err),
        };
        let pid = child.id();

        #[cfg(windows)]
        let root_identity = match (pid, child.raw_handle()) {
            (Some(pid), Some(handle)) => {
                match crate::job_object::ProcessIdentity::duplicate_from(pid, handle) {
                    Ok(identity) => Some(std::sync::Arc::new(identity)),
                    Err(err) => {
                        debug!("failed to retain process identity for child {pid}: {err}");
                        None
                    }
                }
            }
            _ => None,
        };

        #[cfg(unix)]
        let target_identity = capture_target_identity(pid);

        #[cfg(windows)]
        let job = job.and_then(|job| match child.raw_handle() {
            Some(handle) => match job.assign_suspended_process(handle) {
                Ok(true) => Some(job),
                Ok(false) => None,
                Err(err) => {
                    debug!("failed to resume suspended process after job assignment: {err}");
                    child.start_kill().ok();
                    None
                }
            },
            None => {
                debug!("failed to get child process handle for job assignment");
                child.start_kill().ok();
                None
            }
        });

        let stdin = child.stdin.take().map(ChildInput::Std);
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("child process must be started with piped stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("child process must be started with piped stderr"))?;

        #[cfg(unix)]
        let scope: Box<dyn ProcessScope> = Box::new(ProcessGroupScope::new(pid, target_identity));
        #[cfg(windows)]
        let scope: Box<dyn ProcessScope> = Box::new(WindowsProcessScope::new(
            pid,
            job,
            root_identity.clone(),
            WindowsInterrupt::new(pid, wrapper_ctrl_c, None),
        ));

        Ok(SpawnResult {
            handle: Self {
                pid,
                imp: ChildHandleImpl::Tokio(Some(child)),
                scope,
            },
            io: ChildIO {
                stdin,
                output: Some(ChildOutput::Std { stdout, stderr }),
            },
            controller: None,
            #[cfg(unix)]
            target_identity,
            #[cfg(windows)]
            root_identity,
        })
    }

    #[tracing::instrument(skip(command, pty_termios))]
    pub(super) fn spawn_pty(
        command: Command,
        size: PtySize,
        #[cfg(unix)] pty_termios: Option<libc::termios>,
        wrapper_ctrl_c: bool,
    ) -> io::Result<SpawnResult> {
        #[cfg(not(windows))]
        let _ = wrapper_ctrl_c;
        let keep_stdin_open = command.will_open_stdin();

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

        #[cfg(unix)]
        {
            if let Some(file_desc) = controller.as_raw_fd()
                && let Some(mut termios) = pty_termios.or_else(|| {
                    let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
                    let result = unsafe { libc::tcgetattr(file_desc, termios.as_mut_ptr()) };
                    (result == 0).then(|| unsafe { termios.assume_init() })
                })
            {
                // We unset ECHOCTL to disable rendering of the closing of stdin
                // as ^D
                termios.c_lflag &= !(libc::ECHOCTL as libc::tcflag_t);
                if unsafe { libc::tcsetattr(file_desc, libc::TCSANOW, &termios) } != 0 {
                    let e = io::Error::last_os_error();
                    debug!("unable to configure PTY termios: {e}");
                }
            }
        }

        let child = receiver
            .spawn_command(command)
            .map_err(|err| match err.downcast() {
                Ok(err) => err,
                Err(err) => io::Error::other(err),
            })?;

        let pid = child.process_id();

        #[cfg(windows)]
        let root_identity = match (pid, child.as_raw_handle()) {
            (Some(pid), Some(handle)) => {
                match crate::job_object::ProcessIdentity::duplicate_from(pid, handle) {
                    Ok(identity) => Some(std::sync::Arc::new(identity)),
                    Err(err) => {
                        debug!("failed to retain process identity for PTY child {pid}: {err}");
                        None
                    }
                }
            }
            _ => None,
        };

        #[cfg(unix)]
        let target_identity = capture_target_identity(pid);

        #[cfg(windows)]
        let job = pid.and_then(|pid| {
            crate::job_object::JobObject::new()
                .and_then(|job| job.assign_pid(pid).map(|_| job))
                .map_err(|e| debug!("failed to set up job object for PTY process {pid}: {e}"))
                .ok()
        });

        #[cfg(unix)]
        let pty_controller_fd = controller.as_raw_fd();

        let stdin = controller.take_writer().ok();
        let output = controller.try_clone_reader().ok().map(ChildOutput::Pty);

        #[cfg(windows)]
        let mut stdin = stdin;

        // portable-pty 0.9.0 creates ConPTY with PSEUDOCONSOLE_INHERIT_CURSOR,
        // which sends a Device Status Report (DSR) cursor position request
        // (\x1b[6n) on the output pipe during initialization. ConPTY blocks
        // until the host responds with a Cursor Position Report on stdin.
        // Without this response the PTY hangs indefinitely.
        // See https://github.com/vercel/turborepo/issues/11808
        #[cfg(windows)]
        if let Some(ref mut writer) = stdin {
            // Respond with cursor at position (1,1). The actual position
            // doesn't matter — ConPTY just needs a valid CPR to unblock.
            if let Err(e) = writer.write_all(b"\x1b[1;1R") {
                debug!("failed to write ConPTY cursor position response: {e}");
            }
        }

        // Keep a shared handle to the ConPTY input pipe so graceful shutdown
        // can deliver a Ctrl-C keystroke even while stdin forwarding (or an
        // exec stdin guard) owns the writer. This also keeps the input pipe
        // open for the child's lifetime: ConPTY terminates children when
        // their input pipe closes.
        #[cfg(windows)]
        let (stdin, pty_input) = match stdin {
            Some(writer) => {
                let shared: SharedPtyInput = std::sync::Arc::new(std::sync::Mutex::new(writer));
                let writer: Box<dyn io::Write + Send> =
                    Box::new(SharedPtyWriter::new(shared.clone()));
                (Some(writer), Some(shared))
            }
            None => (None, None),
        };

        let stdin = if keep_stdin_open {
            stdin.map(ChildInput::Pty)
        } else {
            None
        };

        #[cfg(unix)]
        let scope: Box<dyn ProcessScope> = Box::new(PtyProcessScope::new(
            pid,
            target_identity,
            pty_controller_fd,
        ));
        #[cfg(windows)]
        let scope: Box<dyn ProcessScope> = Box::new(WindowsProcessScope::new(
            pid,
            job,
            root_identity.clone(),
            WindowsInterrupt::new(pid, wrapper_ctrl_c, pty_input),
        ));

        Ok(SpawnResult {
            handle: Self {
                pid,
                imp: ChildHandleImpl::Pty(child),
                scope,
            },
            io: ChildIO { stdin, output },
            controller: Some(controller),
            #[cfg(unix)]
            target_identity,
            #[cfg(windows)]
            root_identity,
        })
    }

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
            ChildHandleImpl::Pty(child) => {
                // TODO: we currently poll the child to see if it has finished yet which is less
                // than ideal
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            // portable_pty maps the status of being killed by a signal to a 1 exit
                            // code. The only way to tell if the task
                            // exited normally with exit code 1 or got killed by a signal is to
                            // display it as the signal will be included
                            // in the message.
                            let exit_code = if status.exit_code() == 1
                                && status.to_string().contains("Terminated by")
                            {
                                None
                            } else {
                                // This is safe as the portable_pty::ExitStatus's exit code is just
                                // converted from a i32 to an u32 before we get it
                                Some(status.exit_code() as i32)
                            };
                            return Ok(exit_code);
                        }
                        Ok(None) => {
                            // child hasn't finished, we sleep for a short time
                            tokio::time::sleep(CHILD_POLL_INTERVAL).await;
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
        }
    }

    pub(super) async fn kill(&mut self) -> io::Result<()> {
        self.scope.kill();

        match &mut self.imp {
            ChildHandleImpl::Tokio(Some(child)) => child.kill().await,
            ChildHandleImpl::Tokio(None) => Ok(()),
            ChildHandleImpl::Pty(child) => {
                let mut killer = child.clone_killer();
                tokio::task::spawn_blocking(move || killer.kill())
                    .await
                    .map_err(|err| io::Error::other(format!("pty kill task failed: {err}")))?
            }
        }
    }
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
