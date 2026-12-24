/// A collection of signals that are caught by the listeners
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Signal {
    /// Ctrl-C or its Unix equivalents (SIGINT and SIGHUP).
    Interrupt,
    /// A termination request such as SIGTERM.
    Terminate,
}
