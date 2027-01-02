use std::{io, time::Duration};

use portable_pty::MasterPty as PtyController;
use tokio::sync::{mpsc, watch};
use tracing::{debug, trace};

use super::{
    ChildExit, ChildHandle, ShutdownStyle,
    handle::{PROCESS_TREE_DRAIN_POLL_INTERVAL, deadline_elapsed},
};
use crate::PtySize;

#[derive(Clone, Debug)]
pub(super) struct ChildCommandChannel(pub(super) mpsc::UnboundedSender<ChildCommand>);

impl ChildCommandChannel {
    pub(super) fn new() -> (Self, mpsc::UnboundedReceiver<ChildCommand>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (ChildCommandChannel(tx), rx)
    }

    pub(crate) fn shutdown(
        &self,
        shutdown_style: ShutdownStyle,
    ) -> Result<(), mpsc::error::SendError<ChildCommand>> {
        self.0.send(ChildCommand::Shutdown(shutdown_style))
    }

    pub(crate) fn kill(&self) -> Result<(), mpsc::error::SendError<ChildCommand>> {
        self.0.send(ChildCommand::Kill)
    }

    pub(crate) fn resize(&self, size: PtySize) -> Result<(), mpsc::error::SendError<ChildCommand>> {
        self.0.send(ChildCommand::Resize(size))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildCommand {
    Shutdown(ShutdownStyle),
    Kill,
    Resize(PtySize),
}

pub(crate) trait LifecycleHandle: Send + 'static {
    fn pid(&self) -> Option<u32>;
    fn interrupt_process_scope(&mut self);
    fn interrupt_scope_survivors(&mut self);
    fn is_scope_drained(&self) -> bool;
    fn kill_process_scope(&self);
    fn wait(&mut self) -> impl std::future::Future<Output = io::Result<Option<i32>>> + Send;
    fn kill(&mut self) -> impl std::future::Future<Output = io::Result<()>> + Send;
}

impl LifecycleHandle for ChildHandle {
    fn pid(&self) -> Option<u32> {
        ChildHandle::pid(self)
    }

    fn interrupt_process_scope(&mut self) {
        ChildHandle::interrupt_process_scope(self);
    }

    fn interrupt_scope_survivors(&mut self) {
        ChildHandle::interrupt_scope_survivors(self);
    }

    fn is_scope_drained(&self) -> bool {
        ChildHandle::is_scope_drained(self)
    }

    fn kill_process_scope(&self) {
        ChildHandle::kill_process_scope(self);
    }

    fn wait(&mut self) -> impl std::future::Future<Output = io::Result<Option<i32>>> + Send {
        ChildHandle::wait(self)
    }

    fn kill(&mut self) -> impl std::future::Future<Output = io::Result<()>> + Send {
        ChildHandle::kill(self)
    }
}

pub(crate) trait PtyResizer: Send + 'static {
    fn resize(&self, size: PtySize) -> Result<(), String>;
}

impl PtyResizer for Box<dyn PtyController + Send> {
    fn resize(&self, size: PtySize) -> Result<(), String> {
        self.as_ref()
            .resize(size.into())
            .map_err(|err| err.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitOutcome {
    Exited(Option<i32>),
    Failed,
}

impl From<io::Result<Option<i32>>> for WaitOutcome {
    fn from(status: io::Result<Option<i32>>) -> Self {
        match status {
            Ok(code) => Self::Exited(code),
            Err(_) => Self::Failed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildLifecycle {
    Running,
    GracefulChild {
        has_deadline: bool,
        command_rx_open: bool,
    },
    GracefulScope {
        has_deadline: bool,
        command_rx_open: bool,
    },
    KillingChild,
    Exited(ChildExit),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildEvent {
    Resize(PtySize),
    Shutdown(ShutdownStyle),
    Kill,
    CommandChannelClosed,
    DirectChildWait(WaitOutcome),
    DeadlineElapsed,
    ScopeDrained,
    ChildKillFinished { ok: bool },
}

impl ChildEvent {
    fn from_command(command: Option<ChildCommand>) -> Self {
        match command {
            Some(ChildCommand::Resize(size)) => Self::Resize(size),
            Some(ChildCommand::Shutdown(style)) => Self::Shutdown(style),
            Some(ChildCommand::Kill) => Self::Kill,
            None => Self::CommandChannelClosed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildAction {
    None,
    ResizePty(PtySize),
    StartGracefulChild { timeout: Option<Duration> },
    StartScopeDrain,
    ForceKillChild,
    ForceKillScope,
    Finish(ChildExit),
}

impl ChildLifecycle {
    fn start_shutdown(style: ShutdownStyle, command_rx_open: bool) -> (Self, ChildAction) {
        match style {
            ShutdownStyle::Graceful(timeout) => (
                Self::GracefulChild {
                    has_deadline: timeout.is_some(),
                    command_rx_open,
                },
                ChildAction::StartGracefulChild { timeout },
            ),
            ShutdownStyle::Kill => (Self::KillingChild, ChildAction::ForceKillChild),
        }
    }

    pub(super) fn transition(
        self,
        event: ChildEvent,
        default_shutdown: ShutdownStyle,
    ) -> (Self, ChildAction) {
        match (self, event) {
            (Self::Running, ChildEvent::Resize(size)) => {
                (Self::Running, ChildAction::ResizePty(size))
            }
            (Self::Running, ChildEvent::Shutdown(style)) => Self::start_shutdown(style, true),
            (Self::Running, ChildEvent::Kill) => Self::start_shutdown(ShutdownStyle::Kill, true),
            (Self::Running, ChildEvent::CommandChannelClosed) => {
                Self::start_shutdown(default_shutdown, false)
            }
            (Self::Running, ChildEvent::DirectChildWait(outcome)) => {
                let exit = match outcome {
                    WaitOutcome::Exited(Some(code)) => ChildExit::Finished(Some(code)),
                    WaitOutcome::Exited(None) => ChildExit::KilledExternal,
                    WaitOutcome::Failed => ChildExit::Failed,
                };
                (Self::Exited(exit), ChildAction::Finish(exit))
            }
            (
                Self::Running,
                ChildEvent::DeadlineElapsed
                | ChildEvent::ScopeDrained
                | ChildEvent::ChildKillFinished { .. },
            ) => (Self::Running, ChildAction::None),

            (
                Self::GracefulChild {
                    has_deadline,
                    command_rx_open,
                },
                ChildEvent::DirectChildWait(outcome),
            ) => match outcome {
                WaitOutcome::Exited(_) => (
                    Self::GracefulScope {
                        has_deadline,
                        command_rx_open,
                    },
                    ChildAction::StartScopeDrain,
                ),
                WaitOutcome::Failed => (
                    Self::Exited(ChildExit::Failed),
                    ChildAction::Finish(ChildExit::Failed),
                ),
            },
            (Self::GracefulChild { .. }, ChildEvent::Kill) => {
                (Self::KillingChild, ChildAction::ForceKillChild)
            }
            (
                Self::GracefulChild {
                    has_deadline: true, ..
                },
                ChildEvent::DeadlineElapsed,
            ) => (Self::KillingChild, ChildAction::ForceKillChild),
            (
                Self::GracefulChild {
                    has_deadline: false,
                    command_rx_open,
                },
                ChildEvent::DeadlineElapsed,
            ) => (
                Self::GracefulChild {
                    has_deadline: false,
                    command_rx_open,
                },
                ChildAction::None,
            ),
            (Self::GracefulChild { has_deadline, .. }, ChildEvent::CommandChannelClosed) => (
                Self::GracefulChild {
                    has_deadline,
                    command_rx_open: false,
                },
                ChildAction::None,
            ),
            (
                state @ Self::GracefulChild { .. },
                ChildEvent::Shutdown(_)
                | ChildEvent::Resize(_)
                | ChildEvent::ScopeDrained
                | ChildEvent::ChildKillFinished { .. },
            ) => (state, ChildAction::None),

            (Self::GracefulScope { .. }, ChildEvent::ScopeDrained) => (
                Self::Exited(ChildExit::Interrupted),
                ChildAction::Finish(ChildExit::Interrupted),
            ),
            (Self::GracefulScope { .. }, ChildEvent::Kill) => {
                (Self::Exited(ChildExit::Killed), ChildAction::ForceKillScope)
            }
            (
                Self::GracefulScope {
                    has_deadline: true, ..
                },
                ChildEvent::DeadlineElapsed,
            ) => (Self::Exited(ChildExit::Killed), ChildAction::ForceKillScope),
            (
                Self::GracefulScope {
                    has_deadline: false,
                    command_rx_open,
                },
                ChildEvent::DeadlineElapsed,
            ) => (
                Self::GracefulScope {
                    has_deadline: false,
                    command_rx_open,
                },
                ChildAction::None,
            ),
            (Self::GracefulScope { has_deadline, .. }, ChildEvent::CommandChannelClosed) => (
                Self::GracefulScope {
                    has_deadline,
                    command_rx_open: false,
                },
                ChildAction::None,
            ),
            (
                state @ Self::GracefulScope { .. },
                ChildEvent::Shutdown(_)
                | ChildEvent::Resize(_)
                | ChildEvent::DirectChildWait(_)
                | ChildEvent::ChildKillFinished { .. },
            ) => (state, ChildAction::None),

            (Self::KillingChild, ChildEvent::ChildKillFinished { ok }) => {
                let exit = if ok {
                    ChildExit::Killed
                } else {
                    ChildExit::Failed
                };
                (Self::Exited(exit), ChildAction::Finish(exit))
            }
            (
                Self::KillingChild,
                ChildEvent::Resize(_)
                | ChildEvent::Shutdown(_)
                | ChildEvent::Kill
                | ChildEvent::CommandChannelClosed
                | ChildEvent::DirectChildWait(_)
                | ChildEvent::DeadlineElapsed
                | ChildEvent::ScopeDrained,
            ) => (Self::KillingChild, ChildAction::None),

            (Self::Exited(exit), _) => (Self::Exited(exit), ChildAction::None),
        }
    }
}

pub(super) fn should_cleanup_process_scope_after_exit(status: Option<ChildExit>) -> bool {
    status == Some(ChildExit::Finished(Some(0)))
}

pub(super) async fn run_child_lifecycle<H: LifecycleHandle, R: PtyResizer>(
    default_shutdown: ShutdownStyle,
    mut command_rx: mpsc::UnboundedReceiver<ChildCommand>,
    exit_tx: watch::Sender<Option<ChildExit>>,
    mut child: H,
    controller: Option<R>,
) {
    let pid = child.pid();
    debug!("waiting for task: {pid:?}");

    let mut state = ChildLifecycle::Running;
    let mut deadline: Option<tokio::time::Instant> = None;

    loop {
        let event = match state {
            ChildLifecycle::Running => tokio::select! {
                biased;
                command = command_rx.recv() => ChildEvent::from_command(command),
                status = child.wait() => ChildEvent::DirectChildWait(WaitOutcome::from(status)),
            },
            ChildLifecycle::GracefulChild {
                has_deadline,
                command_rx_open,
            } => {
                let active_deadline = has_deadline.then_some(deadline).flatten();
                tokio::select! {
                    status = child.wait() => ChildEvent::DirectChildWait(WaitOutcome::from(status)),
                    command = command_rx.recv(), if command_rx_open => ChildEvent::from_command(command),
                    _ = deadline_elapsed(active_deadline) => ChildEvent::DeadlineElapsed,
                }
            }
            ChildLifecycle::GracefulScope {
                has_deadline,
                command_rx_open,
            } => {
                if child.is_scope_drained() {
                    ChildEvent::ScopeDrained
                } else {
                    let active_deadline = has_deadline.then_some(deadline).flatten();
                    tokio::select! {
                        _ = tokio::time::sleep(PROCESS_TREE_DRAIN_POLL_INTERVAL) => continue,
                        command = command_rx.recv(), if command_rx_open => ChildEvent::from_command(command),
                        _ = deadline_elapsed(active_deadline) => ChildEvent::DeadlineElapsed,
                    }
                }
            }
            ChildLifecycle::KillingChild => {
                let ok = child.kill().await.is_ok();
                ChildEvent::ChildKillFinished { ok }
            }
            ChildLifecycle::Exited(_) => break,
        };

        let (next_state, action) = state.transition(event, default_shutdown);
        state = next_state;

        match action {
            ChildAction::None => {}
            ChildAction::ResizePty(size) => {
                if let Some(controller) = controller.as_ref()
                    && let Err(err) = controller.resize(size)
                {
                    debug!("failed to resize PTY for task {pid:?}: {err}");
                }
            }
            ChildAction::StartGracefulChild { timeout } => {
                debug!("stopping child process");
                child.interrupt_process_scope();
                debug!("waiting for child {pid:?}");
                deadline = timeout.map(|timeout| tokio::time::Instant::now() + timeout);
            }
            ChildAction::StartScopeDrain => {
                child.interrupt_scope_survivors();
            }
            ChildAction::ForceKillChild => {
                debug!("killing child process");
            }
            ChildAction::ForceKillScope => {
                debug!("killing process scope");
                child.kill_process_scope();
                trace!("sending child exit after shutdown");
                exit_tx.send(Some(ChildExit::Killed)).ok();
                drop(controller);
                break;
            }
            ChildAction::Finish(exit) => {
                debug!("child process exited: {exit:?}");
                drop(controller);
                trace!("sending child exit");
                exit_tx.send(Some(exit)).ok();
                break;
            }
        }
    }

    debug!("child process stopped");
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use proptest::prelude::*;

    use super::{
        ChildAction, ChildEvent, ChildExit, ChildLifecycle, ShutdownStyle, WaitOutcome,
        should_cleanup_process_scope_after_exit,
    };
    use crate::PtySize;

    const SAMPLE_TIMEOUT: Duration = Duration::from_millis(500);

    fn sample_size() -> PtySize {
        PtySize::new(30, 100)
    }

    fn all_states() -> Vec<ChildLifecycle> {
        let mut states = vec![ChildLifecycle::Running, ChildLifecycle::KillingChild];
        for has_deadline in [false, true] {
            for command_rx_open in [false, true] {
                states.push(ChildLifecycle::GracefulChild {
                    has_deadline,
                    command_rx_open,
                });
                states.push(ChildLifecycle::GracefulScope {
                    has_deadline,
                    command_rx_open,
                });
            }
        }
        for exit in [
            ChildExit::Finished(Some(0)),
            ChildExit::Finished(Some(1)),
            ChildExit::Finished(None),
            ChildExit::Interrupted,
            ChildExit::Killed,
            ChildExit::KilledExternal,
            ChildExit::Failed,
        ] {
            states.push(ChildLifecycle::Exited(exit));
        }
        states
    }

    fn all_events() -> Vec<ChildEvent> {
        vec![
            ChildEvent::Resize(sample_size()),
            ChildEvent::Shutdown(ShutdownStyle::Graceful(None)),
            ChildEvent::Shutdown(ShutdownStyle::Graceful(Some(SAMPLE_TIMEOUT))),
            ChildEvent::Shutdown(ShutdownStyle::Kill),
            ChildEvent::Kill,
            ChildEvent::CommandChannelClosed,
            ChildEvent::DirectChildWait(WaitOutcome::Exited(Some(0))),
            ChildEvent::DirectChildWait(WaitOutcome::Exited(Some(1))),
            ChildEvent::DirectChildWait(WaitOutcome::Exited(None)),
            ChildEvent::DirectChildWait(WaitOutcome::Failed),
            ChildEvent::DeadlineElapsed,
            ChildEvent::ScopeDrained,
            ChildEvent::ChildKillFinished { ok: true },
            ChildEvent::ChildKillFinished { ok: false },
        ]
    }

    fn all_default_styles() -> [ShutdownStyle; 3] {
        [
            ShutdownStyle::Graceful(None),
            ShutdownStyle::Graceful(Some(SAMPLE_TIMEOUT)),
            ShutdownStyle::Kill,
        ]
    }

    /// Exhaustive single-step transition table for `ChildLifecycle`.
    #[test]
    fn child_lifecycle_single_step_transition_table() {
        for state in all_states() {
            for event in all_events() {
                for default_shutdown in all_default_styles() {
                    let (next, action) = state.transition(event, default_shutdown);
                    match (state, event) {
                        // Completion before stop: terminal exits are sticky across all events.
                        (ChildLifecycle::Exited(exit), _) => {
                            assert_eq!(next, ChildLifecycle::Exited(exit));
                            assert_eq!(action, ChildAction::None);
                        }

                        // Running transitions.
                        (ChildLifecycle::Running, ChildEvent::Resize(size)) => {
                            assert_eq!(next, ChildLifecycle::Running);
                            assert_eq!(action, ChildAction::ResizePty(size));
                        }
                        (
                            ChildLifecycle::Running,
                            ChildEvent::Shutdown(ShutdownStyle::Graceful(timeout)),
                        ) => {
                            assert_eq!(
                                next,
                                ChildLifecycle::GracefulChild {
                                    has_deadline: timeout.is_some(),
                                    command_rx_open: true,
                                }
                            );
                            assert_eq!(action, ChildAction::StartGracefulChild { timeout });
                        }
                        (
                            ChildLifecycle::Running,
                            ChildEvent::Shutdown(ShutdownStyle::Kill) | ChildEvent::Kill,
                        ) => {
                            assert_eq!(next, ChildLifecycle::KillingChild);
                            assert_eq!(action, ChildAction::ForceKillChild);
                        }
                        (ChildLifecycle::Running, ChildEvent::CommandChannelClosed) => {
                            match default_shutdown {
                                ShutdownStyle::Graceful(timeout) => {
                                    assert_eq!(
                                        next,
                                        ChildLifecycle::GracefulChild {
                                            has_deadline: timeout.is_some(),
                                            command_rx_open: false,
                                        }
                                    );
                                    assert_eq!(action, ChildAction::StartGracefulChild { timeout });
                                }
                                ShutdownStyle::Kill => {
                                    assert_eq!(next, ChildLifecycle::KillingChild);
                                    assert_eq!(action, ChildAction::ForceKillChild);
                                }
                            }
                        }
                        (
                            ChildLifecycle::Running,
                            ChildEvent::DirectChildWait(WaitOutcome::Exited(Some(code))),
                        ) => {
                            assert_eq!(
                                next,
                                ChildLifecycle::Exited(ChildExit::Finished(Some(code)))
                            );
                            assert_eq!(
                                action,
                                ChildAction::Finish(ChildExit::Finished(Some(code)))
                            );
                        }
                        (
                            ChildLifecycle::Running,
                            ChildEvent::DirectChildWait(WaitOutcome::Exited(None)),
                        ) => {
                            assert_eq!(next, ChildLifecycle::Exited(ChildExit::KilledExternal));
                            assert_eq!(action, ChildAction::Finish(ChildExit::KilledExternal));
                        }
                        (
                            ChildLifecycle::Running,
                            ChildEvent::DirectChildWait(WaitOutcome::Failed),
                        ) => {
                            assert_eq!(next, ChildLifecycle::Exited(ChildExit::Failed));
                            assert_eq!(action, ChildAction::Finish(ChildExit::Failed));
                        }
                        (
                            ChildLifecycle::Running,
                            ChildEvent::DeadlineElapsed
                            | ChildEvent::ScopeDrained
                            | ChildEvent::ChildKillFinished { .. },
                        ) => {
                            assert_eq!(next, ChildLifecycle::Running);
                            assert_eq!(action, ChildAction::None);
                        }

                        // GracefulChild transitions.
                        (
                            ChildLifecycle::GracefulChild {
                                has_deadline,
                                command_rx_open,
                            },
                            ChildEvent::DirectChildWait(WaitOutcome::Exited(_)),
                        ) => {
                            assert_eq!(
                                next,
                                ChildLifecycle::GracefulScope {
                                    has_deadline,
                                    command_rx_open,
                                }
                            );
                            assert_eq!(action, ChildAction::StartScopeDrain);
                        }
                        (
                            ChildLifecycle::GracefulChild { .. },
                            ChildEvent::DirectChildWait(WaitOutcome::Failed),
                        ) => {
                            assert_eq!(next, ChildLifecycle::Exited(ChildExit::Failed));
                            assert_eq!(action, ChildAction::Finish(ChildExit::Failed));
                        }
                        (ChildLifecycle::GracefulChild { .. }, ChildEvent::Kill)
                        | (
                            ChildLifecycle::GracefulChild {
                                has_deadline: true, ..
                            },
                            ChildEvent::DeadlineElapsed,
                        ) => {
                            assert_eq!(next, ChildLifecycle::KillingChild);
                            assert_eq!(action, ChildAction::ForceKillChild);
                        }
                        (
                            ChildLifecycle::GracefulChild {
                                has_deadline: false,
                                command_rx_open,
                            },
                            ChildEvent::DeadlineElapsed,
                        ) => {
                            assert_eq!(
                                next,
                                ChildLifecycle::GracefulChild {
                                    has_deadline: false,
                                    command_rx_open,
                                }
                            );
                            assert_eq!(action, ChildAction::None);
                        }
                        (
                            ChildLifecycle::GracefulChild { has_deadline, .. },
                            ChildEvent::CommandChannelClosed,
                        ) => {
                            assert_eq!(
                                next,
                                ChildLifecycle::GracefulChild {
                                    has_deadline,
                                    command_rx_open: false,
                                }
                            );
                            assert_eq!(action, ChildAction::None);
                        }
                        (
                            ChildLifecycle::GracefulChild { .. },
                            ChildEvent::Shutdown(_)
                            | ChildEvent::Resize(_)
                            | ChildEvent::ScopeDrained
                            | ChildEvent::ChildKillFinished { .. },
                        ) => {
                            assert_eq!(next, state);
                            assert_eq!(action, ChildAction::None);
                        }

                        // GracefulScope transitions.
                        (ChildLifecycle::GracefulScope { .. }, ChildEvent::ScopeDrained) => {
                            assert_eq!(next, ChildLifecycle::Exited(ChildExit::Interrupted));
                            assert_eq!(action, ChildAction::Finish(ChildExit::Interrupted));
                        }
                        (ChildLifecycle::GracefulScope { .. }, ChildEvent::Kill)
                        | (
                            ChildLifecycle::GracefulScope {
                                has_deadline: true, ..
                            },
                            ChildEvent::DeadlineElapsed,
                        ) => {
                            assert_eq!(next, ChildLifecycle::Exited(ChildExit::Killed));
                            assert_eq!(action, ChildAction::ForceKillScope);
                        }
                        (
                            ChildLifecycle::GracefulScope {
                                has_deadline: false,
                                command_rx_open,
                            },
                            ChildEvent::DeadlineElapsed,
                        ) => {
                            assert_eq!(
                                next,
                                ChildLifecycle::GracefulScope {
                                    has_deadline: false,
                                    command_rx_open,
                                }
                            );
                            assert_eq!(action, ChildAction::None);
                        }
                        (
                            ChildLifecycle::GracefulScope { has_deadline, .. },
                            ChildEvent::CommandChannelClosed,
                        ) => {
                            assert_eq!(
                                next,
                                ChildLifecycle::GracefulScope {
                                    has_deadline,
                                    command_rx_open: false,
                                }
                            );
                            assert_eq!(action, ChildAction::None);
                        }
                        (
                            ChildLifecycle::GracefulScope { .. },
                            ChildEvent::Shutdown(_)
                            | ChildEvent::Resize(_)
                            | ChildEvent::DirectChildWait(_)
                            | ChildEvent::ChildKillFinished { .. },
                        ) => {
                            assert_eq!(next, state);
                            assert_eq!(action, ChildAction::None);
                        }

                        // KillingChild transitions.
                        (ChildLifecycle::KillingChild, ChildEvent::ChildKillFinished { ok }) => {
                            let expected = if ok {
                                ChildExit::Killed
                            } else {
                                ChildExit::Failed
                            };
                            assert_eq!(next, ChildLifecycle::Exited(expected));
                            assert_eq!(action, ChildAction::Finish(expected));
                        }
                        (ChildLifecycle::KillingChild, _) => {
                            assert_eq!(next, ChildLifecycle::KillingChild);
                            assert_eq!(action, ChildAction::None);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn post_exit_scope_cleanup_only_runs_on_clean_zero_exit() {
        let cases = [
            (None, false),
            (Some(ChildExit::Finished(Some(0))), true),
            (Some(ChildExit::Finished(Some(1))), false),
            (Some(ChildExit::Finished(None)), false),
            (Some(ChildExit::Interrupted), false),
            (Some(ChildExit::Killed), false),
            (Some(ChildExit::KilledExternal), false),
            (Some(ChildExit::Failed), false),
        ];
        for (status, expected) in cases {
            assert_eq!(
                should_cleanup_process_scope_after_exit(status),
                expected,
                "unexpected cleanup decision for {status:?}"
            );
        }
    }

    fn shutdown_style_strategy() -> impl Strategy<Value = ShutdownStyle> {
        prop_oneof![
            Just(ShutdownStyle::Graceful(None)),
            Just(ShutdownStyle::Graceful(Some(SAMPLE_TIMEOUT))),
            Just(ShutdownStyle::Kill),
        ]
    }

    fn event_strategy() -> impl Strategy<Value = ChildEvent> {
        prop_oneof![
            Just(ChildEvent::Resize(sample_size())),
            shutdown_style_strategy().prop_map(ChildEvent::Shutdown),
            Just(ChildEvent::Kill),
            Just(ChildEvent::CommandChannelClosed),
            prop_oneof![
                Just(WaitOutcome::Exited(Some(0))),
                Just(WaitOutcome::Exited(Some(1))),
                Just(WaitOutcome::Exited(None)),
                Just(WaitOutcome::Failed),
            ]
            .prop_map(ChildEvent::DirectChildWait),
            Just(ChildEvent::DeadlineElapsed),
            Just(ChildEvent::ScopeDrained),
            any::<bool>().prop_map(|ok| ChildEvent::ChildKillFinished { ok }),
        ]
    }

    /// Independent small oracle tracking only the observable lifecycle
    /// contracts across an arbitrary history of events.
    #[derive(Debug, Default)]
    struct ChildHistoryOracle {
        interrupt_count: usize,
        scope_drain_starts: usize,
        force_kills: usize,
        deadline_active: Option<bool>,
        terminal_exit: Option<ChildExit>,
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn child_lifecycle_histories_preserve_close_and_escalation_invariants(
            default_shutdown in shutdown_style_strategy(),
            events in prop::collection::vec(event_strategy(), 1..40),
        ) {
            let mut state = ChildLifecycle::Running;
            let mut oracle = ChildHistoryOracle::default();

            for event in events {
                let prev = state;
                let (next, action) = state.transition(event, default_shutdown);
                state = next;

                // Completion before stop: once exited, no event changes state or triggers side effects.
                if let Some(exit) = oracle.terminal_exit {
                    prop_assert_eq!(next, ChildLifecycle::Exited(exit));
                    prop_assert_eq!(action, ChildAction::None);
                    continue;
                }

                match action {
                    ChildAction::None => {}
                    ChildAction::ResizePty(_) => {
                        prop_assert_eq!(prev, ChildLifecycle::Running);
                        prop_assert_eq!(next, ChildLifecycle::Running);
                    }
                    ChildAction::StartGracefulChild { timeout } => {
                        prop_assert_eq!(prev, ChildLifecycle::Running);
                        oracle.interrupt_count += 1;
                        oracle.deadline_active = Some(timeout.is_some());
                    }
                    ChildAction::StartScopeDrain => {
                        prop_assert!(
                            matches!(prev, ChildLifecycle::GracefulChild { .. }),
                            "StartScopeDrain only allowed from GracefulChild, saw {prev:?}"
                        );
                        oracle.scope_drain_starts += 1;
                    }
                    ChildAction::ForceKillChild => {
                        prop_assert!(
                            matches!(
                                prev,
                                ChildLifecycle::Running | ChildLifecycle::GracefulChild { .. }
                            ),
                            "ForceKillChild only allowed from Running or GracefulChild, saw {prev:?}"
                        );
                        oracle.force_kills += 1;
                    }
                    ChildAction::ForceKillScope => {
                        prop_assert!(
                            matches!(prev, ChildLifecycle::GracefulScope { .. }),
                            "ForceKillScope only allowed from GracefulScope, saw {prev:?}"
                        );
                        oracle.force_kills += 1;
                        oracle.terminal_exit = Some(ChildExit::Killed);
                    }
                    ChildAction::Finish(exit) => {
                        prop_assert_eq!(next, ChildLifecycle::Exited(exit));
                        oracle.terminal_exit = Some(exit);
                    }
                }

                // Repeated graceful shutdown never sends a second interrupt or changes deadline presence.
                prop_assert!(oracle.interrupt_count <= 1);
                prop_assert!(oracle.scope_drain_starts <= 1);
                prop_assert!(oracle.force_kills <= 1);

                if let ChildLifecycle::GracefulChild { has_deadline, .. }
                | ChildLifecycle::GracefulScope { has_deadline, .. } = next
                {
                    prop_assert_eq!(Some(has_deadline), oracle.deadline_active);
                }

                // Escalation invariants: Kill during graceful phase always triggers a force kill;
                // DeadlineElapsed triggers force kill iff a deadline was armed.
                if matches!(
                    prev,
                    ChildLifecycle::GracefulChild { .. } | ChildLifecycle::GracefulScope { .. }
                ) {
                    if matches!(event, ChildEvent::Kill) {
                        prop_assert!(matches!(
                            action,
                            ChildAction::ForceKillChild | ChildAction::ForceKillScope
                        ));
                    }
                    if matches!(event, ChildEvent::DeadlineElapsed) {
                        if oracle.deadline_active == Some(true) {
                            prop_assert!(matches!(
                                action,
                                ChildAction::ForceKillChild | ChildAction::ForceKillScope
                            ));
                        } else {
                            prop_assert_eq!(action, ChildAction::None);
                            prop_assert_eq!(next, prev);
                        }
                    }
                    if matches!(event, ChildEvent::Shutdown(_) | ChildEvent::Resize(_)) {
                        prop_assert_eq!(action, ChildAction::None);
                        prop_assert_eq!(next, prev);
                    }
                }
            }
        }
    }
}
