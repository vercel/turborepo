//! Unix child spawning for regular processes and pseudoterminals.

use std::io;

use portable_pty::MasterPty as PtyController;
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
            ProcessGroupScope, ProcessScope, PtyProcessScope, capture_target_identity,
        },
    },
};

impl ChildHandle {
    #[tracing::instrument(skip(command))]
    pub(in crate::child) fn spawn_normal(
        command: Command,
        wrapper_ctrl_c: bool,
    ) -> io::Result<SpawnResult> {
        let _ = wrapper_ctrl_c;

        let mut command = std::process::Command::from(command);

        // Create a new process group so we can send signals (e.g. SIGINT) to
        // the child and all of its descendants via kill(-pgid, sig).
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);

        let mut child = TokioCommand::from(command).spawn()?;
        let pid = child.id();
        let target_identity = capture_target_identity(pid);
        let io = take_tokio_io(&mut child)?;
        let scope: Box<dyn ProcessScope> = Box::new(ProcessGroupScope::new(pid, target_identity));

        Ok(SpawnResult {
            handle: ChildHandle {
                pid,
                imp: ChildHandleImpl::Tokio(Some(child)),
                scope,
            },
            io,
            controller: None,
            target_identity,
        })
    }

    #[tracing::instrument(skip(command, pty_termios))]
    pub(in crate::child) fn spawn_pty(
        command: Command,
        size: PtySize,
        pty_termios: Option<libc::termios>,
        wrapper_ctrl_c: bool,
    ) -> io::Result<SpawnResult> {
        let _ = wrapper_ctrl_c;
        let keep_stdin_open = command.will_open_stdin();

        let PtyProcess {
            controller,
            child,
            pid,
        } = spawn_pty_process(command, size, |controller| {
            configure_pty_termios(controller, pty_termios);
        })?;

        let target_identity = capture_target_identity(pid);
        let pty_controller_fd = controller.as_raw_fd();
        let PtyIo { stdin, output } = take_pty_io(controller.as_ref());

        let stdin = if keep_stdin_open {
            stdin.map(ChildInput::Pty)
        } else {
            None
        };

        let scope: Box<dyn ProcessScope> = Box::new(PtyProcessScope::new(
            pid,
            target_identity,
            pty_controller_fd,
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
            target_identity,
        })
    }
}

fn configure_pty_termios(
    controller: &(dyn PtyController + Send),
    pty_termios: Option<libc::termios>,
) {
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
