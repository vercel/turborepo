//! `process`
//!
//! This module contains the code that is responsible for running the commands
//! that are queued by run. It consists of a set of child processes that are
//! spawned and managed by the manager. The manager is responsible for
//! running these processes to completion, forwarding signals, and closing
//! them when the manager is closed.
//!
//! As of now, the manager will execute futures in a random order, and
//! must be either `wait`ed on or `stop`ped to drive state.

#![cfg_attr(windows, feature(windows_process_extensions_show_window))]
#![deny(clippy::all)]

mod child;
mod command;
#[cfg(windows)]
mod job_object;
#[cfg(any(windows, test))]
mod process_tree;

use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

pub use command::Command;
/// The shell-style exit code for a finished child process: signal deaths on
/// Unix map to `128 + signal`, and an exited process reports its own code.
pub fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + signal;
    }
    status.code().unwrap_or(1)
}

/// Kill-on-close process tree containment, shared with setup's installers.
#[cfg(windows)]
pub use job_object::JobObject;
use tokio::{sync::watch, task::JoinSet};
use tracing::{debug, trace};
use turborepo_task_id::TaskId;

pub use self::child::{Child, ChildExit, ChildStdin};

/// A child process that owns this process's terminal while it runs.
pub struct SpawnedChild {
    child: Arc<shared_child::SharedChild>,
    _foreground: turborepo_signals::ForegroundChild,
}

impl std::ops::Deref for SpawnedChild {
    type Target = shared_child::SharedChild;

    fn deref(&self) -> &Self::Target {
        &self.child
    }
}

/// Spawns a child in a way where SIGINT is correctly forwarded to the child.
pub fn spawn_child(mut command: std::process::Command) -> io::Result<SpawnedChild> {
    let mut foreground = turborepo_signals::foreground_child()?;
    let shared_child = Arc::new(shared_child::SharedChild::spawn(&mut command)?);
    foreground.set_child(shared_child.id())?;

    Ok(SpawnedChild {
        child: shared_child,
        _foreground: foreground,
    })
}

/// Hands this process off to `command` (`turbo exec`'s program, or the turbo
/// a global turbo defers to), so killing this process kills it too. This
/// process becomes `command` (`execve`) and returns only if it cannot start:
/// SIGKILL, every other signal, job control, and the exit status, including
/// a signal death, reach or come from `command` as if it ran directly.
#[cfg(unix)]
pub fn hand_off(mut command: std::process::Command) -> io::Result<std::process::ExitStatus> {
    use std::{io::Write, os::unix::process::CommandExt};
    // Nothing buffered may be lost with the process image.
    let _ = turborepo_stdio::stdout().flush();
    let _ = turborepo_stdio::stderr().flush();
    Err(command.exec())
}

/// Hands this process off to `command`, so killing this process kills it too.
/// Windows has no `execve`: `command` runs as a [`spawn_contained_child`], and
/// its exit status, including an `NTSTATUS` value, is returned unchanged.
#[cfg(windows)]
pub fn hand_off(command: std::process::Command) -> io::Result<std::process::ExitStatus> {
    spawn_contained_child(command)?.wait()
}

/// Starts `command` with its process tree tied to this process: terminating
/// this process (CI cancellation, an IDE's stop button, `taskkill /F`) also
/// terminates the program and every process it starts. Windows never
/// cascades termination by itself. Ctrl+C is handled as in [`spawn_child`].
///
/// The program starts suspended, joins a kill-on-close job object, and only
/// then runs, so even descendants it starts immediately are in the job. Like
/// task jobs, this is best effort: a program that cannot join a job (for
/// example under a parent job that forbids nesting) runs uncontained.
#[cfg(windows)]
pub fn spawn_contained_child(mut command: std::process::Command) -> io::Result<ContainedChild> {
    use std::os::windows::{io::AsRawHandle, process::CommandExt};

    // The child shares our console, which delivers Ctrl+C to it directly.
    // Swallow the event so this process stays alive to report its status.
    let mut foreground = turborepo_signals::foreground_child()?;
    let job = job_object::JobObject::new()
        .map_err(|err| debug!("failed to create a job object: {err}"))
        .ok();
    if job.is_some() {
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED);
    }
    let mut child = command.spawn()?;
    foreground.set_child(child.id())?;
    let job = match job {
        Some(job) => match job.assign_suspended_process(child.as_raw_handle()) {
            Ok(joined) => joined.then_some(job),
            Err(err) => {
                // Its threads could not be resumed, so the program never ran.
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        },
        None => None,
    };
    Ok(ContainedChild {
        child,
        job,
        _foreground: foreground,
    })
}

/// A program started by [`spawn_contained_child`].
#[cfg(windows)]
pub struct ContainedChild {
    child: std::process::Child,
    job: Option<job_object::JobObject>,
    _foreground: turborepo_signals::ForegroundChild,
}

#[cfg(windows)]
impl ContainedChild {
    /// Waits for the program to exit on its own, then releases the job:
    /// anything it deliberately left running (a daemon, an editor window)
    /// outlives this process, as it would had the program run directly.
    /// Only terminating this process while the program runs kills the tree.
    pub fn wait(mut self) -> io::Result<std::process::ExitStatus> {
        let status = self.child.wait()?;
        if let Some(job) = &self.job
            && let Err(err) = job.release_on_close()
        {
            debug!("failed to release the job object: {err}");
        }
        Ok(status)
    }
}

/// A process manager that is responsible for spawning and managing child
/// processes. When the manager is Open, new child processes can be spawned
/// using `spawn`. When the manager is Closed, all currently-running children
/// will be closed, and no new children can be spawned.
#[derive(Debug, Clone)]
pub struct ProcessManager {
    state: Arc<Mutex<ProcessManagerInner>>,
    closed: watch::Sender<bool>,
    use_pty: bool,
    #[cfg(not(unix))]
    wrapper_ctrl_c: bool,
    #[cfg(unix)]
    pty_termios: Option<libc::termios>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagerLifecycle {
    Open,
    Closing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpawnDecision {
    Allow,
    RejectClosing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopTasksDecision {
    RemoveAndStop,
    IgnoreClosing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PtyResizeDecision {
    Unchanged,
    RecordOnly,
    RecordAndNotifyRunning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChildCloseAction {
    StopDefault,
    Shutdown(Option<Duration>),
    Kill,
    Wait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CloseTransition {
    next: ManagerLifecycle,
    child_action: ChildCloseAction,
    mark_children_closing: bool,
}

impl ManagerLifecycle {
    const fn is_closing(self) -> bool {
        matches!(self, Self::Closing)
    }

    const fn on_spawn(self) -> SpawnDecision {
        match self {
            Self::Open => SpawnDecision::Allow,
            Self::Closing => SpawnDecision::RejectClosing,
        }
    }

    const fn on_stop_tasks(self) -> StopTasksDecision {
        match self {
            Self::Open => StopTasksDecision::RemoveAndStop,
            Self::Closing => StopTasksDecision::IgnoreClosing,
        }
    }

    const fn on_pty_resize(self, use_pty: bool, size_changed: bool) -> PtyResizeDecision {
        if !size_changed {
            return PtyResizeDecision::Unchanged;
        }
        match (self, use_pty) {
            (Self::Open, true) => PtyResizeDecision::RecordAndNotifyRunning,
            _ => PtyResizeDecision::RecordOnly,
        }
    }

    const fn on_close(self, mode: CloseMode) -> CloseTransition {
        let child_action = match mode {
            CloseMode::Stop => ChildCloseAction::StopDefault,
            CloseMode::Shutdown(stop_timeout) => ChildCloseAction::Shutdown(stop_timeout),
            CloseMode::Kill => ChildCloseAction::Kill,
            CloseMode::Wait => ChildCloseAction::Wait,
        };
        CloseTransition {
            next: Self::Closing,
            child_action,
            mark_children_closing: true,
        }
    }
}

#[derive(Debug)]
struct ProcessManagerInner {
    lifecycle: ManagerLifecycle,
    children: HashMap<TaskId<'static>, Vec<child::Child>>,
    size: Option<PtySize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseMode {
    Stop,
    Shutdown(Option<Duration>),
    Kill,
    Wait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtySize {
    rows: u16,
    cols: u16,
}

impl ProcessManager {
    fn lock_state(&self) -> MutexGuard<'_, ProcessManagerInner> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `wrapper_ctrl_c` is whether the npm wrapper owns Ctrl-C and relays it
    /// over a pipe, so Windows children need a synthesized console event.
    pub fn new(use_pty: bool, wrapper_ctrl_c: bool) -> Self {
        debug!("spawning children with pty: {use_pty}");
        #[cfg(unix)]
        let _ = wrapper_ctrl_c;
        let (closed, _) = watch::channel(false);
        Self {
            state: Arc::new(Mutex::new(ProcessManagerInner {
                lifecycle: ManagerLifecycle::Open,
                children: HashMap::new(),
                size: None,
            })),
            closed,
            use_pty,
            #[cfg(not(unix))]
            wrapper_ctrl_c,
            #[cfg(unix)]
            pty_termios: use_pty.then(capture_stdout_termios).flatten(),
        }
    }

    /// Construct a process manager and infer if pty should be used
    pub fn infer(wrapper_ctrl_c: bool) -> Self {
        let use_pty = !cfg!(windows) && turborepo_stdio::stdout().is_terminal();
        Self::new(use_pty, wrapper_ctrl_c)
    }

    pub fn running_task_ids(&self) -> Vec<String> {
        let lock = self.lock_state();
        let mut task_ids = lock
            .children
            .iter()
            .filter(|(_, children)| children.iter().any(|child| !child.has_exited()))
            .map(|(task_id, _)| task_id.to_string())
            .collect::<Vec<_>>();
        task_ids.sort();
        task_ids
    }

    /// Returns whether children will be spawned attached to a pseudoterminal
    pub fn use_pty(&self) -> bool {
        self.use_pty
    }

    /// Returns whether or not closing a child's stdin will result in it
    /// immediately exiting.
    pub fn closing_stdin_ends_process(&self) -> bool {
        let transport = if self.use_pty {
            child::ChildTransport::Pty
        } else {
            child::ChildTransport::Pipe
        };
        child::closing_stdin_ends_process(transport, child::TargetPlatform::current())
    }
}

impl ProcessManager {
    /// Spawn a new child process to run the given command.
    ///
    /// The handle of the child can be either waited or stopped by the caller,
    /// as well as the entire process manager.
    ///
    /// If spawn returns None, the process manager is closed and the child
    /// process was not spawned. If spawn returns Some(Err), the process
    /// manager is open, but the child process failed to spawn.
    ///
    /// The task_id is used to track which processes belong to which tasks,
    /// enabling selective stopping of processes by task.
    pub fn spawn(
        &self,
        command: Command,
        stop_timeout: Duration,
        task_id: TaskId<'static>,
    ) -> Option<io::Result<child::Child>> {
        let label = tracing::enabled!(tracing::Level::TRACE)
            .then(|| command.label())
            .unwrap_or_default();
        trace!("acquiring lock for spawning {label}");
        let mut lock = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        trace!("acquired lock for spawning {label}");
        if lock.lifecycle.on_spawn() == SpawnDecision::RejectClosing {
            debug!("process manager closing");
            return None;
        }
        let pty_size = self.use_pty.then(|| lock.pty_size()).flatten();
        #[cfg(unix)]
        let child = child::Child::spawn_with_termios(
            command,
            child::ShutdownStyle::Graceful(Some(stop_timeout)),
            pty_size,
            self.pty_termios,
        );
        #[cfg(not(unix))]
        let child = child::Child::spawn_with_wrapper(
            command,
            child::ShutdownStyle::Graceful(Some(stop_timeout)),
            pty_size,
            self.wrapper_ctrl_c,
        );
        if let Ok(child) = &child {
            lock.children
                .entry(task_id)
                .or_default()
                .push(child.clone());
        }
        trace!("releasing lock for spawning {label}");
        Some(child)
    }

    /// Stop the process manager, closing all child processes. On posix systems
    /// this will send SIGINT to the process group for non-PTY children and to
    /// the direct child for PTY children. On Windows, children spawned under
    /// ConPTY receive a Ctrl-C keystroke via the pseudoconsole input; other
    /// children share turbo's console and are expected to receive console
    /// Ctrl-C events directly, with a force kill after the child stop
    /// timeout as the fallback.
    pub async fn stop(&self) {
        self.close(CloseMode::Stop).await
    }

    /// Gracefully shut down all child processes, optionally escalating to a
    /// force kill after `stop_timeout` elapses.
    pub async fn shutdown(&self, stop_timeout: Option<Duration>) {
        self.close(CloseMode::Shutdown(stop_timeout)).await
    }

    /// Force kill all child processes immediately.
    pub async fn kill_all(&self) {
        self.close(CloseMode::Kill).await
    }

    /// Stop all processes associated with the given task IDs.
    /// This is used to selectively restart tasks without shutting down
    /// the entire process manager.
    pub async fn stop_tasks(&self, task_ids: &[TaskId<'static>]) {
        let children_to_stop: Vec<_> = {
            let mut lock = self.lock_state();

            if lock.lifecycle.on_stop_tasks() == StopTasksDecision::IgnoreClosing {
                return;
            }

            task_ids
                .iter()
                .filter_map(|task_id| lock.children.remove(task_id))
                .flatten()
                .collect()
        };

        debug!(
            "stopping {} processes for {} tasks",
            children_to_stop.len(),
            task_ids.len()
        );

        let mut set = JoinSet::new();
        for child in children_to_stop {
            set.spawn(async move {
                let mut child = child;
                child.stop().await
            });
        }

        while let Some(out) = set.join_next().await {
            trace!("process exited: {:?}", out);
        }
    }

    /// Stop the process manager, waiting for all child processes to exit.
    ///
    /// If you want to set a timeout, use `tokio::time::timeout` and
    /// `Self::stop` if the timeout elapses.
    pub async fn wait(&self) {
        self.close(CloseMode::Wait).await
    }

    /// Close the process manager, running the given callback on each child
    ///
    /// note: this is designed to be called multiple times, ie calling close
    /// with two different strategies will propagate both signals to the child
    /// processes. clearing the task queue and re-enabling spawning are both
    /// idempotent operations
    async fn close(&self, close_mode: CloseMode) {
        let mut set = JoinSet::new();

        {
            let mut lock = self.lock_state();
            let transition = lock.lifecycle.on_close(close_mode);
            lock.lifecycle = transition.next;
            self.closed.send_replace(transition.next.is_closing());

            for child in lock.children.values().flatten() {
                if transition.mark_children_closing {
                    child.set_closing();
                }
                let child = child.clone();
                let child_action = transition.child_action;
                set.spawn(async move {
                    let mut child = child;
                    match child_action {
                        ChildCloseAction::StopDefault => child.stop().await,
                        ChildCloseAction::Shutdown(stop_timeout) => {
                            child
                                .shutdown(child::ShutdownStyle::Graceful(stop_timeout))
                                .await
                        }
                        ChildCloseAction::Kill => child.kill().await,
                        ChildCloseAction::Wait => child.wait().await,
                    }
                });
            }
        }

        debug!("waiting for {} processes to exit", set.len());

        while let Some(out) = set.join_next().await {
            trace!("process exited: {:?}", out);
        }

        {
            let mut lock = self.lock_state();
            lock.children.clear();
        }
    }

    /// Wait until the process manager starts closing.
    pub async fn wait_closed(&self) {
        let mut rx = self.closed.subscribe();
        let _ = rx.wait_for(|closed| *closed).await;
    }

    pub fn set_pty_size(&self, rows: u16, cols: u16) {
        let size = PtySize::new(rows, cols);
        let mut lock = self.lock_state();
        let decision = lock
            .lifecycle
            .on_pty_resize(self.use_pty, lock.size != Some(size));
        if decision == PtyResizeDecision::Unchanged {
            return;
        }
        lock.size = Some(size);

        if decision == PtyResizeDecision::RecordAndNotifyRunning {
            for child in lock.children.values().flatten() {
                if !child.has_exited() {
                    child.resize(size.rows, size.cols);
                }
            }
        }
    }

    pub fn is_closing(&self) -> bool {
        self.lock_state().lifecycle.is_closing()
    }
}

#[cfg(unix)]
fn capture_stdout_termios() -> Option<libc::termios> {
    let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    let result = unsafe { libc::tcgetattr(libc::STDOUT_FILENO, termios.as_mut_ptr()) };
    (result == 0).then(|| unsafe { termios.assume_init() })
}

impl ProcessManagerInner {
    fn pty_size(&mut self) -> Option<PtySize> {
        if self.size.is_none() {
            self.size = PtySize::from_tty();
        }
        self.size
    }
}

impl PtySize {
    pub fn new(rows: u16, cols: u16) -> Self {
        Self {
            rows: rows.max(1),
            cols: cols.max(1),
        }
    }

    fn from_tty() -> Option<Self> {
        console::Term::stdout()
            .size_checked()
            .map(|(rows, cols)| Self::new(rows, cols))
    }
}

impl From<PtySize> for portable_pty::PtySize {
    fn from(size: PtySize) -> Self {
        Self {
            rows: size.rows,
            cols: size.cols,
            pixel_width: 0,
            pixel_height: 0,
        }
    }
}

impl Default for PtySize {
    fn default() -> Self {
        Self { rows: 24, cols: 80 }
    }
}

#[cfg(test)]
mod test {
    use std::{fs, time::Instant};

    use futures::{StreamExt, stream::FuturesUnordered};
    use test_case::test_case;
    use tokio::{join, time::sleep};

    use super::*;

    fn get_command() -> Command {
        get_script_command("sleep_5_interruptable.js")
    }

    fn get_script_command(script_name: &str) -> Command {
        let mut cmd = Command::new("node");
        cmd.args([format!("./test/scripts/{script_name}")]);
        cmd
    }

    fn test_task_id() -> TaskId<'static> {
        TaskId::new("test-pkg", "test-task")
    }

    #[cfg(unix)]
    fn process_exists(pid: libc::pid_t) -> bool {
        crate::child::process_scope::is_pid_alive(pid)
    }

    #[cfg(unix)]
    async fn wait_for_process_to_exit(pid: libc::pid_t) {
        for _ in 0..500 {
            if !process_exists(pid) {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }

        panic!("process {pid} should have exited");
    }

    const STOPPED_EXIT: Option<ChildExit> = Some(if cfg!(windows) {
        ChildExit::Killed
    } else {
        ChildExit::Interrupted
    });

    #[test]
    fn manager_lifecycle_single_step_transition_table() {
        let lifecycles = [ManagerLifecycle::Open, ManagerLifecycle::Closing];
        let close_modes = [
            CloseMode::Stop,
            CloseMode::Shutdown(None),
            CloseMode::Shutdown(Some(Duration::from_secs(1))),
            CloseMode::Kill,
            CloseMode::Wait,
        ];

        for lifecycle in lifecycles {
            assert_eq!(
                lifecycle.is_closing(),
                lifecycle == ManagerLifecycle::Closing
            );
            assert_eq!(
                lifecycle.on_spawn(),
                match lifecycle {
                    ManagerLifecycle::Open => SpawnDecision::Allow,
                    ManagerLifecycle::Closing => SpawnDecision::RejectClosing,
                }
            );
            assert_eq!(
                lifecycle.on_stop_tasks(),
                match lifecycle {
                    ManagerLifecycle::Open => StopTasksDecision::RemoveAndStop,
                    ManagerLifecycle::Closing => StopTasksDecision::IgnoreClosing,
                }
            );

            for use_pty in [false, true] {
                for size_changed in [false, true] {
                    let expected = if !size_changed {
                        PtyResizeDecision::Unchanged
                    } else if lifecycle == ManagerLifecycle::Open && use_pty {
                        PtyResizeDecision::RecordAndNotifyRunning
                    } else {
                        PtyResizeDecision::RecordOnly
                    };
                    assert_eq!(lifecycle.on_pty_resize(use_pty, size_changed), expected);
                }
            }

            for mode in close_modes {
                let transition = lifecycle.on_close(mode);
                let expected_action = match mode {
                    CloseMode::Stop => ChildCloseAction::StopDefault,
                    CloseMode::Shutdown(timeout) => ChildCloseAction::Shutdown(timeout),
                    CloseMode::Kill => ChildCloseAction::Kill,
                    CloseMode::Wait => ChildCloseAction::Wait,
                };
                assert_eq!(
                    transition,
                    CloseTransition {
                        next: ManagerLifecycle::Closing,
                        child_action: expected_action,
                        mark_children_closing: true,
                    }
                );
            }
        }
    }

    mod manager_lifecycle_proptest {
        use proptest::prelude::*;

        use super::*;

        #[derive(Debug, Clone, Copy)]
        enum ManagerOp {
            Spawn,
            StopTasks,
            SetPtySize(u16, u16),
            Close(CloseMode),
        }

        fn close_mode_strategy() -> impl Strategy<Value = CloseMode> {
            prop_oneof![
                Just(CloseMode::Stop),
                Just(CloseMode::Shutdown(None)),
                Just(CloseMode::Shutdown(Some(Duration::from_millis(500)))),
                Just(CloseMode::Kill),
                Just(CloseMode::Wait),
            ]
        }

        fn op_strategy() -> impl Strategy<Value = ManagerOp> {
            prop_oneof![
                Just(ManagerOp::Spawn),
                Just(ManagerOp::StopTasks),
                (1u16..=4u16, 1u16..=4u16).prop_map(|(r, c)| ManagerOp::SetPtySize(r, c)),
                close_mode_strategy().prop_map(ManagerOp::Close),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            #[test]
            fn manager_lifecycle_histories_preserve_closing_monotonicity_and_close_escalation(
                use_pty in any::<bool>(),
                ops in prop::collection::vec(op_strategy(), 1..30),
            ) {
                let mut lifecycle = ManagerLifecycle::Open;
                let mut recorded_size: Option<PtySize> = None;
                let mut oracle_closing = false;

                for op in ops {
                    match op {
                        ManagerOp::Spawn => {
                            let decision = lifecycle.on_spawn();
                            if oracle_closing {
                                prop_assert_eq!(decision, SpawnDecision::RejectClosing);
                            } else {
                                prop_assert_eq!(decision, SpawnDecision::Allow);
                            }
                        }
                        ManagerOp::StopTasks => {
                            let decision = lifecycle.on_stop_tasks();
                            if oracle_closing {
                                prop_assert_eq!(decision, StopTasksDecision::IgnoreClosing);
                            } else {
                                prop_assert_eq!(decision, StopTasksDecision::RemoveAndStop);
                            }
                        }
                        ManagerOp::SetPtySize(rows, cols) => {
                            let next_size = PtySize::new(rows, cols);
                            let changed = recorded_size != Some(next_size);
                            let decision = lifecycle.on_pty_resize(use_pty, changed);
                            if !changed {
                                prop_assert_eq!(decision, PtyResizeDecision::Unchanged);
                            } else {
                                recorded_size = Some(next_size);
                                if use_pty && !oracle_closing {
                                    prop_assert_eq!(
                                        decision,
                                        PtyResizeDecision::RecordAndNotifyRunning
                                    );
                                } else {
                                    prop_assert_eq!(decision, PtyResizeDecision::RecordOnly);
                                }
                            }
                        }
                        ManagerOp::Close(mode) => {
                            let transition = lifecycle.on_close(mode);
                            lifecycle = transition.next;
                            oracle_closing = true;
                            prop_assert_eq!(lifecycle, ManagerLifecycle::Closing);
                            prop_assert!(lifecycle.is_closing());
                            prop_assert!(transition.mark_children_closing);
                            match mode {
                                CloseMode::Stop => {
                                    prop_assert_eq!(
                                        transition.child_action,
                                        ChildCloseAction::StopDefault
                                    );
                                }
                                CloseMode::Shutdown(timeout) => {
                                    prop_assert_eq!(
                                        transition.child_action,
                                        ChildCloseAction::Shutdown(timeout)
                                    );
                                }
                                CloseMode::Kill => {
                                    prop_assert_eq!(
                                        transition.child_action,
                                        ChildCloseAction::Kill
                                    );
                                }
                                CloseMode::Wait => {
                                    prop_assert_eq!(
                                        transition.child_action,
                                        ChildCloseAction::Wait
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn test_basic() {
        let manager = ProcessManager::new(false, false);
        let mut child = manager
            .spawn(
                get_script_command("hello_world.js"),
                Duration::from_secs(2),
                test_task_id(),
            )
            .unwrap()
            .unwrap();
        let mut out = Vec::new();
        let exit = child.wait_with_piped_outputs(&mut out).await.unwrap();
        assert_eq!(exit, Some(ChildExit::Finished(Some(0))));
        assert_eq!(out, b"hello world\n");
    }

    #[tokio::test]
    async fn test_closed() {
        let manager = ProcessManager::new(false, false);
        let mut child = manager
            .spawn(get_command(), Duration::from_secs(2), test_task_id())
            .unwrap()
            .unwrap();
        let mut out = Vec::new();
        let (exit, _) = join! {
            child.wait_with_piped_outputs(&mut out),
            manager.stop(),
        };
        let exit = exit.unwrap();
        assert_eq!(exit, STOPPED_EXIT,);
        assert_eq!(
            out, b"",
            "child process should exit before output is printed"
        );
        assert!(manager.is_closing());
        assert!(manager.running_task_ids().is_empty());

        assert!(
            manager
                .spawn(get_command(), Duration::from_secs(2), test_task_id())
                .is_none()
        );

        manager.stop().await;
        assert!(manager.is_closing());
        assert!(manager.running_task_ids().is_empty());
    }

    #[tokio::test]
    async fn test_message_after_stop() {
        let manager = ProcessManager::new(false, false);
        let mut child = manager
            .spawn(
                get_script_command("hello_world.js"),
                Duration::from_secs(2),
                test_task_id(),
            )
            .unwrap()
            .unwrap();

        let exit = child.wait().await;
        assert_eq!(exit, Some(ChildExit::Finished(Some(0))));
        assert!(manager.running_task_ids().is_empty());

        manager.stop().await;

        let kill_code = child.kill().await;
        assert_eq!(kill_code, Some(ChildExit::Finished(Some(0))));

        let code = child.wait().await;
        assert_eq!(code, Some(ChildExit::Finished(Some(0))));
    }

    #[test_case("stop", "sleep_5_interruptable.js", STOPPED_EXIT)]
    #[test_case("wait", "hello_world.js", Some(ChildExit::Finished(Some(0))))]
    #[tokio::test]
    async fn test_stop_multiple_tasks_shared(
        strategy: &str,
        script: &str,
        expected: Option<ChildExit>,
    ) {
        let manager = ProcessManager::new(false, false);
        let tasks = FuturesUnordered::new();

        for i in 0..4 {
            let command = get_script_command(script);
            let task_id = TaskId::new("test-pkg", &format!("task-{i}")).into_owned();
            let mut child = manager
                .spawn(command, Duration::from_secs(1), task_id)
                .unwrap()
                .unwrap();
            tasks.push(tokio::spawn(async move { child.wait().await }));
        }

        match strategy {
            "stop" => manager.stop().await,
            "wait" => manager.wait().await,
            _ => panic!("unknown strategy"),
        }

        assert!(
            tasks.all(|v| async { v.unwrap() == expected }).await,
            "not all tasks returned the correct code: {expected:?}"
        );
    }

    #[tokio::test]
    async fn test_wait_multiple_tasks() {
        let manager = ProcessManager::new(false, false);

        let mut out = Vec::new();
        let mut child = manager
            .spawn(get_command(), Duration::from_secs(1), test_task_id())
            .unwrap()
            .unwrap();

        let start_time = Instant::now();

        let (exit, _, _) = join! {
            child.wait_with_piped_outputs(&mut out),
            manager.wait(),
            manager.stop(),
        };

        assert_eq!(exit.unwrap(), STOPPED_EXIT);
        assert_eq!(
            out, b"",
            "child process was stopped before any output was written"
        );

        let finish_time = Instant::now();

        assert!((finish_time - start_time).lt(&Duration::from_secs(2)));
    }

    #[tokio::test]
    async fn test_stop_tasks_selective() {
        let manager = ProcessManager::new(false, false);
        let task_id_1 = TaskId::new("pkg-a", "build").into_owned();
        let task_id_2 = TaskId::new("pkg-b", "build").into_owned();

        let mut child1 = manager
            .spawn(get_command(), Duration::from_secs(2), task_id_1.clone())
            .unwrap()
            .unwrap();
        let mut child2 = manager
            .spawn(get_command(), Duration::from_secs(2), task_id_2)
            .unwrap()
            .unwrap();

        manager.stop_tasks(&[task_id_1]).await;

        assert_eq!(child1.wait().await, STOPPED_EXIT);
        assert!(!child1.is_closing());

        manager.stop().await;

        assert_eq!(child2.wait().await, STOPPED_EXIT);
        assert!(child2.is_closing());
    }

    #[tokio::test]
    async fn test_stop_tasks_during_close() {
        let manager = ProcessManager::new(false, false);
        let task_id = TaskId::new("pkg-a", "build").into_owned();

        let mut child = manager
            .spawn(get_command(), Duration::from_secs(2), task_id.clone())
            .unwrap()
            .unwrap();

        let task_ids = [task_id];
        let (_, _) = join! {
            manager.stop(),
            manager.stop_tasks(&task_ids),
        };

        assert_eq!(child.wait().await, STOPPED_EXIT);
        assert!(child.is_closing());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_shutdown_can_be_force_killed() {
        let manager = ProcessManager::new(false, false);
        let mut child = manager
            .spawn(
                get_script_command("sleep_5_ignore.js"),
                Duration::from_secs(30),
                test_task_id(),
            )
            .unwrap()
            .unwrap();
        let (mut writer, reader) = OutputBuffer::new();
        let mut output_child = child.clone();
        let output_task = tokio::spawn(async move {
            output_child
                .wait_with_piped_outputs(&mut writer)
                .await
                .unwrap()
        });

        reader.wait_for("here", Duration::from_secs(10)).await;

        let shutdown_manager = manager.clone();
        let shutdown = tokio::spawn(async move {
            shutdown_manager.shutdown(None).await;
        });

        reader
            .wait_for("received SIGINT, ignoring", Duration::from_secs(5))
            .await;
        assert!(
            !shutdown.is_finished(),
            "graceful shutdown should still be waiting before force kill"
        );

        manager.kill_all().await;
        shutdown.await.unwrap();

        assert_eq!(output_task.await.unwrap(), Some(ChildExit::Killed));
        assert_eq!(child.wait().await, Some(ChildExit::Killed));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_shutdown_waits_for_process_group_after_child_exit() {
        let manager = ProcessManager::new(false, false);
        let pid_file =
            std::env::temp_dir().join(format!("turbo-process-grandchild-{}", std::process::id()));
        let _ = fs::remove_file(&pid_file);

        let script = format!(
            "trap 'exit 0' INT; sh -c 'trap \"\" INT TERM; while true; do sleep 0.2; done' & echo \
             $! > {}; while true; do sleep 0.2; done",
            pid_file.display()
        );
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        let mut child = manager
            .spawn(command, Duration::from_secs(30), test_task_id())
            .unwrap()
            .unwrap();
        let child_pid = child.pid().expect("child pid") as libc::pid_t;

        let grandchild_pid = loop {
            if let Ok(contents) = fs::read_to_string(&pid_file)
                && let Ok(pid) = contents.trim().parse::<libc::pid_t>()
            {
                break pid;
            }
            sleep(Duration::from_millis(10)).await;
        };

        let shutdown_manager = manager.clone();
        let shutdown = tokio::spawn(async move {
            shutdown_manager.shutdown(None).await;
        });

        wait_for_process_to_exit(child_pid).await;
        assert!(
            !shutdown.is_finished(),
            "shutdown should wait for the still-running process group"
        );
        assert!(
            process_exists(grandchild_pid),
            "grandchild should still be running before force kill"
        );

        manager.kill_all().await;
        tokio::time::timeout(Duration::from_secs(5), shutdown)
            .await
            .expect("shutdown should finish after force kill")
            .expect("shutdown task should not panic");
        assert_eq!(child.wait().await, Some(ChildExit::Killed));
        wait_for_process_to_exit(grandchild_pid).await;

        let _ = fs::remove_file(pid_file);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_successful_task_cleans_up_long_lived_worker_after_output_drain() {
        let manager = ProcessManager::new(false, false);
        let marker_file = std::env::temp_dir().join(format!(
            "turbo-normal-exit-marker-never-{}",
            std::process::id()
        ));
        let pid_file = std::env::temp_dir().join(format!(
            "turbo-normal-exit-worker-never-{}",
            std::process::id()
        ));
        let _ = fs::remove_file(&marker_file);
        let _ = fs::remove_file(&pid_file);

        let mut command = Command::new("node");
        command.args([
            std::ffi::OsString::from("./test/scripts/normal_exit_worker.js"),
            marker_file.as_os_str().to_os_string(),
            pid_file.as_os_str().to_os_string(),
            std::ffi::OsString::from("never"),
        ]);
        let mut child = manager
            .spawn(command, Duration::from_secs(30), test_task_id())
            .unwrap()
            .unwrap();

        let mut worker_pid = None;
        for _ in 0..50 {
            if let Ok(contents) = fs::read_to_string(&pid_file)
                && let Ok(pid) = contents.trim().parse::<libc::pid_t>()
            {
                worker_pid = Some(pid);
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
        let worker_pid = worker_pid.expect("worker pid file should have been written");

        assert!(
            process_exists(worker_pid),
            "worker process {worker_pid} should be alive before output drain"
        );

        let mut output = Vec::new();
        let exit = tokio::time::timeout(
            Duration::from_secs(5),
            child.wait_with_piped_outputs(&mut output),
        )
        .await
        .expect("successful output drain should not hang on a long-lived worker")
        .expect("output drain should succeed");

        let _ = fs::remove_file(&marker_file);
        let _ = fs::remove_file(&pid_file);

        assert_eq!(exit, Some(ChildExit::Finished(Some(0))));
        wait_for_process_to_exit(worker_pid).await;
    }

    #[cfg(unix)]
    struct OutputBuffer {
        bytes: Arc<Mutex<Vec<u8>>>,
        updates: watch::Sender<usize>,
    }

    #[cfg(unix)]
    impl OutputBuffer {
        fn new() -> (Self, OutputReader) {
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let (updates_tx, updates_rx) = watch::channel(0);
            (
                Self {
                    bytes: bytes.clone(),
                    updates: updates_tx,
                },
                OutputReader {
                    bytes,
                    updates: updates_rx,
                },
            )
        }
    }

    #[cfg(unix)]
    impl io::Write for OutputBuffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.bytes.lock().unwrap().extend_from_slice(buf);
            self.updates.send_modify(|count| *count += 1);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[cfg(unix)]
    struct OutputReader {
        bytes: Arc<Mutex<Vec<u8>>>,
        updates: watch::Receiver<usize>,
    }

    #[cfg(unix)]
    impl OutputReader {
        fn snapshot(&self) -> String {
            String::from_utf8_lossy(&self.bytes.lock().unwrap()).into_owned()
        }

        async fn wait_for(&self, needle: &str, timeout: Duration) -> String {
            let mut rx = self.updates.clone();
            let output = tokio::time::timeout(timeout, async {
                loop {
                    rx.borrow_and_update();
                    let output = self.snapshot();
                    if output.contains(needle) {
                        return output;
                    }
                    if rx.changed().await.is_err() {
                        return self.snapshot();
                    }
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "timed out waiting for {needle:?}; output so far:\n{}",
                    self.snapshot()
                )
            });
            assert!(
                output.contains(needle),
                "output ended before {needle:?}; output:\n{output}"
            );
            output
        }
    }

    #[test]
    fn test_pty_size_clamps_zero_dimensions() {
        assert_eq!(PtySize::new(0, 0), PtySize::new(1, 1));
        assert_eq!(PtySize::new(0, 80), PtySize::new(1, 80));
        assert_eq!(PtySize::new(24, 0), PtySize::new(24, 1));
        let converted = portable_pty::PtySize::from(PtySize::new(0, 0));
        assert_eq!(
            (
                converted.rows,
                converted.cols,
                converted.pixel_width,
                converted.pixel_height
            ),
            (1, 1, 0, 0)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_process_manager_set_pty_size_resizes_running_and_future_children() {
        let manager = ProcessManager::new(true, false);
        manager.set_pty_size(24, 80);

        let first_task_id = TaskId::new("test-pkg", "first").into_owned();
        let mut first_child = manager
            .spawn(
                get_script_command("pty_resize.js"),
                Duration::from_secs(2),
                first_task_id.clone(),
            )
            .unwrap()
            .unwrap();
        let (mut first_writer, first_reader) = OutputBuffer::new();
        let first_output_task = tokio::spawn(async move {
            first_child
                .wait_with_piped_outputs(&mut first_writer)
                .await
                .unwrap()
        });

        first_reader
            .wait_for("ready", Duration::from_secs(10))
            .await;
        assert!(
            first_reader.snapshot().contains("init:24x80"),
            "missing initial size:\n{}",
            first_reader.snapshot()
        );

        manager.set_pty_size(24, 80);
        manager.set_pty_size(35, 110);
        first_reader
            .wait_for("resize:35x110", Duration::from_secs(5))
            .await;

        manager.stop_tasks(&[first_task_id]).await;
        let first_exit = tokio::time::timeout(Duration::from_secs(5), first_output_task)
            .await
            .expect("timed out waiting for first PTY child")
            .unwrap();
        assert_eq!(first_exit, STOPPED_EXIT);

        let first_output = first_reader.snapshot();
        assert_eq!(
            first_output.matches("resize:").count(),
            1,
            "duplicate size update should not emit extra resize:\n{first_output}"
        );

        let second_task_id = TaskId::new("test-pkg", "second").into_owned();
        let mut second_child = manager
            .spawn(
                get_script_command("pty_resize.js"),
                Duration::from_secs(2),
                second_task_id,
            )
            .unwrap()
            .unwrap();
        let (mut second_writer, second_reader) = OutputBuffer::new();
        let second_output_task = tokio::spawn(async move {
            second_child
                .wait_with_piped_outputs(&mut second_writer)
                .await
                .unwrap()
        });

        second_reader
            .wait_for("ready", Duration::from_secs(10))
            .await;
        let second_output = second_reader.snapshot();
        assert!(
            second_output.contains("init:35x110"),
            "future child should start with updated size:\n{second_output}"
        );
        assert!(
            !second_output.contains("resize:"),
            "future child should not observe resize before another update:\n{second_output}"
        );

        manager.stop().await;
        let second_exit = tokio::time::timeout(Duration::from_secs(5), second_output_task)
            .await
            .expect("timed out waiting for second PTY child")
            .unwrap();
        assert_eq!(second_exit, STOPPED_EXIT);
    }

    #[tokio::test]
    async fn test_process_manager_wait_closed_wakes_on_stop() {
        let manager = ProcessManager::new(false, false);

        let wait_before = manager.wait_closed();
        tokio::pin!(wait_before);
        assert!(
            futures::poll!(wait_before.as_mut()).is_pending(),
            "wait_closed should remain pending before stop"
        );

        let stop_manager = manager.clone();
        let stop_task = tokio::spawn(async move {
            stop_manager.stop().await;
        });

        tokio::time::timeout(Duration::from_secs(2), wait_before)
            .await
            .expect("wait_closed should wake when stop starts");
        stop_task.await.unwrap();

        tokio::time::timeout(Duration::from_secs(1), manager.wait_closed())
            .await
            .expect("wait_closed should return immediately after stop");
    }
}
