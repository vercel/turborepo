use std::time::Duration;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ChildExit {
    Finished(Option<i32>),
    /// The child process exited during graceful shutdown.
    Interrupted,
    /// The child process was killed, it could either be explicitly killed or it
    /// did not respond to an interrupt and was killed as a result
    Killed,
    /// The child process was killed by someone else. Note that on
    /// windows, it is not possible to distinguish between whether
    /// the process exited normally or was killed
    KilledExternal,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownStyle {
    /// On Unix this sends SIGINT to the process group for non-PTY children and
    /// to the direct child for PTY children. On Windows, a Ctrl-C keystroke is
    /// written to the child's ConPTY input when one exists; children attached
    /// to turbo's real console instead rely on externally delivered console
    /// events or an explicit kill.
    ///
    /// `Graceful(Some(timeout))` escalates to `Kill` after `timeout` elapses.
    /// `Graceful(None)` waits indefinitely until an explicit `Kill` command
    /// arrives.
    Graceful(Option<Duration>),

    Kill,
}
