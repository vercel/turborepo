//! Windows child spawning for regular processes and pseudoterminals.

use std::{
    io::{self, Write as _},
    os::windows::process::CommandExt as _,
    sync::{Arc, Mutex},
};

use tokio::process::Command as TokioCommand;
use tracing::debug;

use super::{
    ChildHandle, ChildHandleImpl, PtyHandle, PtyIo, PtyProcess, SpawnResult, spawn_pty_process,
    take_pty_io, take_tokio_io,
};
use crate::{
    Command, PtySize,
    child::{
        ChildIO, ChildInput,
        process_scope::{
            ProcessScope, SharedPtyInput, SharedPtyWriter, WindowsInterrupt, WindowsProcessScope,
        },
    },
    job_object::{JobObject, ProcessIdentity},
};

impl ChildHandle {
    #[tracing::instrument(skip(command))]
    pub(in crate::child) fn spawn_normal(
        command: Command,
        wrapper_ctrl_c: bool,
    ) -> io::Result<SpawnResult> {
        let command_for_fallback = command.clone();

        let mut command = std::process::Command::from(command);

        let job = match JobObject::new() {
            Ok(job) => Some(job),
            Err(err) => {
                debug!("failed to create Windows JobObject: {err}");
                None
            }
        };

        if wrapper_ctrl_c {
            command.show_window(windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE as u16);
        }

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

        let root_identity = match (pid, child.raw_handle()) {
            (Some(pid), Some(handle)) => match ProcessIdentity::duplicate_from(pid, handle) {
                Ok(identity) => Some(Arc::new(identity)),
                Err(err) => {
                    debug!("failed to retain process identity for child {pid}: {err}");
                    None
                }
            },
            _ => None,
        };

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

        let io = take_tokio_io(&mut child)?;

        let scope: Box<dyn ProcessScope> = Box::new(WindowsProcessScope::new(
            pid,
            job,
            root_identity.clone(),
            WindowsInterrupt::new(pid, wrapper_ctrl_c, None),
        ));

        Ok(SpawnResult {
            handle: ChildHandle {
                pid,
                imp: ChildHandleImpl::Tokio(Some(child)),
                scope,
            },
            io,
            controller: None,
            root_identity,
        })
    }

    #[tracing::instrument(skip(command))]
    pub(in crate::child) fn spawn_pty(
        command: Command,
        size: PtySize,
        wrapper_ctrl_c: bool,
    ) -> io::Result<SpawnResult> {
        let keep_stdin_open = command.will_open_stdin();
        let PtyProcess {
            controller,
            child,
            pid,
        } = spawn_pty_process(command, size, |_| {})?;

        let root_identity = match (pid, child.as_raw_handle()) {
            (Some(pid), Some(handle)) => match ProcessIdentity::duplicate_from(pid, handle) {
                Ok(identity) => Some(Arc::new(identity)),
                Err(err) => {
                    debug!("failed to retain process identity for PTY child {pid}: {err}");
                    None
                }
            },
            _ => None,
        };

        let job = pid.and_then(|pid| {
            JobObject::new()
                .and_then(|job| job.assign_pid(pid).map(|_| job))
                .map_err(|e| debug!("failed to set up job object for PTY process {pid}: {e}"))
                .ok()
        });

        let PtyIo { mut stdin, output } = take_pty_io(controller.as_ref());

        // portable-pty 0.9.0 creates ConPTY with PSEUDOCONSOLE_INHERIT_CURSOR,
        // which sends a Device Status Report (DSR) cursor position request
        // (\x1b[6n) on the output pipe during initialization. ConPTY blocks
        // until the host responds with a Cursor Position Report on stdin.
        // Without this response the PTY hangs indefinitely.
        // See https://github.com/vercel/turborepo/issues/11808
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
        let (stdin, pty_input) = match stdin {
            Some(writer) => {
                let shared: SharedPtyInput = Arc::new(Mutex::new(writer));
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

        let scope: Box<dyn ProcessScope> = Box::new(WindowsProcessScope::new(
            pid,
            job,
            root_identity.clone(),
            WindowsInterrupt::new(pid, wrapper_ctrl_c, pty_input),
        ));

        let pty = match PtyHandle::new(child) {
            Ok(pty) => pty,
            Err(err) => {
                // The handle is not constructed, so clean up the process scope here.
                scope.kill();
                return Err(err);
            }
        };

        Ok(SpawnResult {
            handle: ChildHandle {
                pid,
                imp: ChildHandleImpl::Pty(pty),
                scope,
            },
            io: ChildIO { stdin, output },
            controller: Some(controller),
            root_identity,
        })
    }
}
