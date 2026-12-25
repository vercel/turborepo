//! Windows process scopes that graceful shutdown signals and drains as one
//! unit.
//!
//! Each child is contained in a Job Object and retains a query handle to the
//! root process so descendant cleanup cannot be confused by PID reuse. A
//! ConPTY child receives Ctrl-C as a keystroke on its pseudoconsole input, a
//! child whose npm wrapper owns Ctrl-C receives a synthesized console event,
//! and a child attached to turbo's console receives the event from Windows
//! itself.

use std::{
    io::{self, Write},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use tracing::debug;

use super::ProcessScope;
use crate::job_object::{
    JobObject, ProcessIdentity, has_descendant_processes, terminate_descendant_processes,
};

const WINDOWS_DESCENDANT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

pub(in crate::child) type SharedPtyInput = Arc<Mutex<Box<dyn Write + Send>>>;

/// A `Write` handle to the ConPTY input pipe that shares ownership with the
/// shutdown scope so the shutdown path can inject a Ctrl-C while stdin
/// forwarding holds the writer.
pub(in crate::child) struct SharedPtyWriter(SharedPtyInput);

impl SharedPtyWriter {
    pub(in crate::child) fn new(shared: SharedPtyInput) -> Self {
        Self(shared)
    }
}

impl Write for SharedPtyWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .flush()
    }
}

fn run_child_console_helper(pid: u32, command: &str) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };

    std::process::Command::new(exe)
        .arg("__internal_windows_ctrl_c")
        .arg(command)
        .arg(pid.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn send_ctrl_c_to_child_console(pid: u32) -> bool {
    run_child_console_helper(pid, "ctrl_c")
}

/// How a Windows scope delivers the initial graceful interrupt.
pub(in crate::child) enum WindowsInterrupt {
    /// ConPTY children receive Ctrl-C as a keystroke on the pseudoconsole
    /// input.
    ConPty(SharedPtyInput),
    /// A child whose npm wrapper owns Ctrl-C receives a synthesized console
    /// event.
    WrapperConsole(u32),
    /// A child attached to turbo's console receives the OS Ctrl-C event
    /// itself.
    External,
}

impl WindowsInterrupt {
    pub(in crate::child) fn new(
        pid: Option<u32>,
        wrapper_ctrl_c: bool,
        pty_input: Option<SharedPtyInput>,
    ) -> Self {
        if let Some(pty_input) = pty_input {
            Self::ConPty(pty_input)
        } else if wrapper_ctrl_c && let Some(pid) = pid {
            Self::WrapperConsole(pid)
        } else {
            Self::External
        }
    }

    fn send(&self, pid: Option<u32>) -> bool {
        match self {
            Self::ConPty(pty_input) => {
                let mut writer = pty_input
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match writer.write_all(b"\x03").and_then(|()| writer.flush()) {
                    Ok(()) => {
                        debug!("wrote Ctrl-C to ConPTY input for child {pid:?}");
                        true
                    }
                    Err(err) => {
                        debug!("failed to write Ctrl-C to ConPTY input: {err}");
                        false
                    }
                }
            }
            Self::WrapperConsole(pid) => {
                let sent = send_ctrl_c_to_child_console(*pid);
                if sent {
                    debug!("generated console Ctrl-C for child console {pid}");
                } else {
                    debug!("failed to generate console Ctrl-C for child console {pid}");
                }
                sent
            }
            Self::External => false,
        }
    }
}

pub(in crate::child) struct WindowsProcessScope {
    pid: Option<u32>,
    job: Option<JobObject>,
    root_identity: Option<Arc<ProcessIdentity>>,
    interrupt: WindowsInterrupt,
    descendant_drain_started: OnceLock<Instant>,
}

impl WindowsProcessScope {
    pub(in crate::child) fn new(
        pid: Option<u32>,
        job: Option<JobObject>,
        root_identity: Option<Arc<ProcessIdentity>>,
        interrupt: WindowsInterrupt,
    ) -> Self {
        Self {
            pid,
            job,
            root_identity,
            interrupt,
            descendant_drain_started: OnceLock::new(),
        }
    }

    fn has_active_job(&self) -> bool {
        self.job
            .as_ref()
            .is_some_and(|job| match job.active_processes() {
                Ok(active_processes) => active_processes > 0,
                Err(err) => {
                    debug!("failed to query job object: {err}");
                    false
                }
            })
    }

    fn has_running_descendants(&self) -> bool {
        match &self.root_identity {
            Some(identity) => match has_descendant_processes(identity) {
                Ok(has_descendants) => has_descendants,
                Err(err) => {
                    debug!("failed to query descendant processes: {err}");
                    false
                }
            },
            None => false,
        }
    }

    fn terminate_process_tree(&self) {
        if let Some(job) = &self.job
            && let Err(err) = job.terminate()
        {
            debug!("failed to terminate job object: {err}");
        }

        if let Some(identity) = &self.root_identity
            && let Err(err) = terminate_descendant_processes(identity)
        {
            debug!("failed to terminate descendant process tree: {err}");
        }
    }
}

impl ProcessScope for WindowsProcessScope {
    fn interrupt(&mut self) {
        let _ = self.interrupt.send(self.pid);
    }

    fn interrupt_survivors(&mut self) {}

    fn is_drained(&self) -> bool {
        let has_active_job = self.has_active_job();
        let has_descendants = self.job.is_none() && self.has_running_descendants();

        if !has_active_job && !has_descendants {
            return true;
        }

        // PID snapshots are only a fallback for runners where Job Object
        // assignment fails. After the parent exits they can match unrelated
        // reused PIDs, so never let that path wait forever.
        if has_descendants {
            let deadline = *self
                .descendant_drain_started
                .get_or_init(|| Instant::now() + WINDOWS_DESCENDANT_DRAIN_TIMEOUT);
            if Instant::now() >= deadline {
                debug!(
                    "timed out waiting for Windows descendant process tree after direct child exit"
                );
                return true;
            }
        }

        false
    }

    fn kill(&self) {
        self.terminate_process_tree();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, Write},
        sync::{Arc, Mutex},
    };

    use super::{ProcessScope, SharedPtyInput, WindowsInterrupt, WindowsProcessScope};

    struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn interrupt_routing_keeps_conpty_and_console_cases_apart() {
        let writer: Box<dyn Write + Send> = Box::new(Vec::new());
        let input: SharedPtyInput = Arc::new(Mutex::new(writer));

        assert!(matches!(
            WindowsInterrupt::new(Some(11), true, Some(input)),
            WindowsInterrupt::ConPty(_)
        ));
        assert!(matches!(
            WindowsInterrupt::new(Some(11), true, None),
            WindowsInterrupt::WrapperConsole(11)
        ));
        assert!(matches!(
            WindowsInterrupt::new(Some(11), false, None),
            WindowsInterrupt::External
        ));
        assert!(matches!(
            WindowsInterrupt::new(None, true, None),
            WindowsInterrupt::External
        ));
    }

    #[test]
    fn conpty_interrupt_writes_ctrl_c_keystroke() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let writer: Box<dyn Write + Send> = Box::new(SharedBuffer(bytes.clone()));
        let input: SharedPtyInput = Arc::new(Mutex::new(writer));

        assert!(WindowsInterrupt::ConPty(input).send(Some(7)));
        assert_eq!(bytes.lock().unwrap().as_slice(), b"\x03");
    }

    #[test]
    fn external_interrupt_does_not_synthesize_input() {
        assert!(!WindowsInterrupt::External.send(None));
    }

    #[test]
    fn scope_without_processes_is_drained_and_kill_is_a_noop() {
        let scope = WindowsProcessScope::new(None, None, None, WindowsInterrupt::External);

        assert!(ProcessScope::is_drained(&scope));
        ProcessScope::kill(&scope);
    }
}
