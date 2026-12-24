/// A collection of signals that are caught by the listeners
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Signal {
    /// Ctrl-C on Windows, or SIGINT and SIGHUP on Unix.
    Interrupt,
    /// SIGTERM on Unix.
    Terminate,
}
