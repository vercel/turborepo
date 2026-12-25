//! Per-platform process scopes that graceful shutdown signals and drains as
//! one unit.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(all(unix, test))]
pub(super) use self::unix::{GracefulDescendant, descendants_needing_fallback, mark_group_targets};
#[cfg(unix)]
pub(super) use self::unix::{
    ProcessGroupScope, PtyProcessScope, TargetIdentity, capture_target_identity,
    process_group_matches_identity, signal_process_group,
};
#[cfg(all(unix, test))]
pub(crate) use self::unix::{has_live_member_in_process_group, is_pid_alive};
#[cfg(windows)]
pub(super) use self::windows::{
    SharedPtyInput, SharedPtyWriter, WindowsInterrupt, WindowsProcessScope,
};

/// A set of processes owned by one child that shutdown signals and drains.
pub(super) trait ProcessScope: Send {
    /// Deliver the initial graceful interrupt to the scope.
    fn interrupt(&mut self);

    /// Signal survivors the initial interrupt did not reach.
    fn interrupt_survivors(&mut self);

    /// Whether every process in the scope has exited.
    fn is_drained(&self) -> bool;

    /// Kill every process left in the scope.
    fn kill(&self);
}
