#![allow(clippy::disallowed_macros)]

use std::{collections::HashSet, future::Future, sync::Arc, time::Duration};

use globwalk::PatternSet;
use miette::{Diagnostic, SourceSpan};
use thiserror::Error;
use tokio::{select, sync::broadcast, task::JoinHandle};
use tracing::{debug, trace};
use turborepo_config::resolve_turbo_config_path;
use turborepo_repository::package_graph::PackageName;
use turborepo_repository_watcher::{
    PackageChangeEvent, PackageChangesWatcher as PackageChangesWatcherTrait, WatchStack,
    WatchStackError,
    globwatcher::{GlobSet, GlobWatcher},
    package_changes_watcher::{PackageChangesWatcher, startup_timeout_secs},
};
use turborepo_run as run;
use turborepo_run::{
    RemoteCacheStatus, Run, RunBuilderInput, RunFrontend, RunSession, Workspace,
    builder::RunBuilder, opts::Error as OptsError,
};
use turborepo_run_cache::{OutputWatcher, OutputWatcherError};
use turborepo_scope::target_selector::InvalidSelectorError;
use turborepo_signals::{
    ShutdownReason, SignalHandler, SignalSubscriber, SubscriberGuard, listeners::get_signal,
};
use turborepo_telemetry::events::command::CommandEventBuilder;
use turborepo_tracing::TurboSubscriber;

mod state;

use self::state::{
    RerunPlan, RunTrigger, ShutdownTrigger, WatchAction, WatchState, WatchTaskSelection, plan_rerun,
};

struct InProcessOutputWatcher {
    glob_watcher: Arc<GlobWatcher>,
}

impl OutputWatcher for InProcessOutputWatcher {
    fn get_changed_outputs(
        &self,
        hash: String,
        output_globs: PatternSet,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<HashSet<String>, OutputWatcherError>> + Send>,
    > {
        let glob_watcher = self.glob_watcher.clone();
        let candidates: HashSet<String> = output_globs.inclusions().iter().cloned().collect();
        Box::pin(async move {
            glob_watcher
                .get_changed_globs(hash, candidates, Duration::from_millis(100))
                .await
                .map_err(|e| OutputWatcherError(Box::new(e)))
        })
    }

    fn notify_outputs_written(
        &self,
        hash: String,
        output_globs: PatternSet,
        _time_saved: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), OutputWatcherError>> + Send>>
    {
        let glob_watcher = self.glob_watcher.clone();
        Box::pin(async move {
            let glob_set =
                GlobSet::new(output_globs).map_err(|e| OutputWatcherError(Box::new(e)))?;
            glob_watcher
                .watch_globs(hash, glob_set, Duration::from_millis(100))
                .await
                .map_err(|e| OutputWatcherError(Box::new(e)))
        })
    }
}

/// Selects managed tools for one run exactly like a new `turbo run` does:
/// `None` for an unmanaged repository, an error with `turbo setup` guidance
/// for missing, stale or drifted managed state.
pub type ManagedSelector =
    Box<dyn Fn() -> Result<Option<Arc<run::ManagedRun>>, run::Error> + Send + Sync>;

fn managed_identity(selection: Option<&Arc<run::ManagedRun>>) -> Option<&str> {
    selection.map(|tools| tools.snapshot().fingerprint())
}

fn announce_task_list(event: turborepo_log::TaskEvent) {
    if let Some(logger) = turborepo_log::global_logger() {
        logger.task_event(&event);
    }
}

pub struct WatchClient {
    run: Arc<Run>,
    workspace: Workspace,
    session: RunSession,
    remote_cache_status: RemoteCacheStatus,
    select_managed: ManagedSelector,
    watched_packages: HashSet<PackageName>,
    lifecycle: WatchRunLifecycle<run::RunStopper>,
    _watching: WatchStack,
    _package_changes_watcher: PackageChangesWatcher,
    output_watcher: Arc<dyn OutputWatcher>,
    package_change_events: broadcast::Receiver<PackageChangeEvent>,
    base: RunBuilderInput,
    telemetry: CommandEventBuilder,
    handler: SignalHandler,
    shutdown_guard: Option<SubscriberGuard>,
    frontend: RunFrontend,
    experimental_write_cache: bool,
}

fn watch_builder_input(
    base: &RunBuilderInput,
    experimental_write_cache: bool,
    managed_environment: Option<Arc<run::ManagedRun>>,
) -> RunBuilderInput {
    let mut input = base.clone();
    if !experimental_write_cache {
        input.opts.cache_opts.cache.remote.write = false;
        input.opts.cache_opts.cache.remote.read = false;
    }
    input.managed_environment = managed_environment;
    input.root_config = None;
    input
}

struct RunHandle<S> {
    stopper: S,
    run_task: JoinHandle<Result<i32, run::Error>>,
}

struct WatchRunLifecycle<S> {
    active_runs: Vec<RunHandle<S>>,
    background_stoppers: Vec<S>,
}

impl<S: Clone> WatchRunLifecycle<S> {
    fn new() -> Self {
        Self {
            active_runs: Vec::new(),
            background_stoppers: Vec::new(),
        }
    }

    fn push(&mut self, handle: RunHandle<S>) {
        self.active_runs.push(handle);
    }

    async fn settle_completed(&mut self) -> Vec<run::Error> {
        let mut failures = Vec::new();
        while !self.active_runs.is_empty() {
            let result = (&mut self.active_runs[0].run_task).await;
            let handle = self.active_runs.remove(0);
            self.background_stoppers.push(handle.stopper);
            if let Ok(Err(error)) = result {
                failures.push(error);
            }
        }
        failures
    }

    async fn stop_tasks<F, Fut>(&self, mut stop: F)
    where
        F: FnMut(S) -> Fut,
        Fut: Future<Output = ()>,
    {
        for handle in &self.active_runs {
            stop(handle.stopper.clone()).await;
        }
        for stopper in &self.background_stoppers {
            stop(stopper.clone()).await;
        }
    }

    async fn stop_for_rediscovery<F, Fut>(&mut self, mut stop: F)
    where
        F: FnMut(S) -> Fut,
        Fut: Future<Output = ()>,
    {
        for stopper in self.background_stoppers.drain(..) {
            stop(stopper).await;
        }
        for handle in self.active_runs.drain(..) {
            stop(handle.stopper).await;
            let _ = handle.run_task.await;
        }
    }

    async fn drain_for_shutdown<F, Fut>(&mut self, mut stop: F) -> Vec<S>
    where
        F: FnMut(S) -> Fut,
        Fut: Future<Output = ()>,
    {
        let mut stoppers = std::mem::take(&mut self.background_stoppers);
        for stopper in &stoppers {
            stop(stopper.clone()).await;
        }
        for handle in self.active_runs.drain(..) {
            let RunHandle { stopper, run_task } = handle;
            stop(stopper.clone()).await;
            let _ = run_task.await;
            stoppers.push(stopper);
        }
        stoppers
    }
}

fn slowest_files_hint(slowest: &[turborepo_scm::SlowestFile]) -> String {
    use std::fmt::Write as _;

    const MAX_LISTED: usize = 3;
    if slowest.is_empty() {
        return String::new();
    }
    let mut hint = String::from(" Slowest files to hash:");
    for f in slowest.iter().take(MAX_LISTED) {
        let secs = f.duration.as_secs_f64();
        if f.in_flight {
            let _ = write!(hint, "\n  {} ({secs:.1}s, still hashing)", f.path);
        } else {
            let _ = write!(hint, "\n  {} ({secs:.1}s)", f.path);
        }
    }
    hint
}

#[derive(Debug, Error, Diagnostic)]
pub enum Error {
    #[error("File watcher error: {0}")]
    FileWatcher(#[from] turborepo_filewatch::WatchError),
    #[error("Failed to initialize file watcher: {0}")]
    FileWatcherStartup(#[from] turborepo_filewatch::SubscribeError),
    #[error("Package watcher error: {0}")]
    PackageWatcher(String),
    #[error("Could not get current executable.")]
    CurrentExe(std::io::Error),
    #[error("Could not start `turbo`.")]
    Start(std::io::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Run(#[from] run::Error),
    #[error("`--since` is not supported in Watch Mode.")]
    SinceNotSupported,
    #[error(transparent)]
    Opts(#[from] OptsError),
    #[error("Invalid filter pattern")]
    InvalidSelector(#[from] InvalidSelectorError),
    #[error("Filter cannot contain a git range in Watch Mode.")]
    GitRangeInFilter {
        #[source_code]
        filter: String,
        #[label]
        span: SourceSpan,
    },
    #[error(
        "Timed out after {0}s waiting for the file watcher to become ready. This usually means a \
         large file is slowing the initial hash.{1}\nRemove or .gitignore it, or raise the limit \
         with TURBO_WATCH_STARTUP_TIMEOUT (seconds)."
    )]
    FileWatchingTimeout(u64, String),
    #[error("Failed to subscribe to signal handler. Shutting down.")]
    NoSignalHandler,
    #[error("Watch interrupted due to signal.")]
    SignalInterrupt,
    #[error("Package change channel closed.")]
    PackageChangeClosed,
    #[error("Package change channel lagged.")]
    PackageChangeLagged,
    #[error(
        "Managed tools changed after `turbo watch` started. Restart `turbo watch` to use them."
    )]
    ManagedToolsChanged,
    #[error("Invalid config: {0}")]
    Config(#[from] turborepo_config::Error),
    #[error(transparent)]
    SignalListener(#[from] turborepo_signals::listeners::Error),
}

impl From<WatchStackError> for Error {
    fn from(error: WatchStackError) -> Self {
        match error {
            WatchStackError::Watch(error) => Self::FileWatcher(error),
            WatchStackError::PackageWatcher(error) => Self::PackageWatcher(error),
        }
    }
}

trait WatchRunner {
    async fn run_trigger(&mut self, trigger: RunTrigger) -> Result<(), Error>;
}

fn record_channel_event(
    state: &mut WatchState,
    event: Result<PackageChangeEvent, broadcast::error::RecvError>,
    now: Duration,
) {
    match event {
        Ok(event) => {
            debug!(?event, "received package change event");
            state.on_event(event, now);
        }
        Err(broadcast::error::RecvError::Closed) => {
            state.on_shutdown(ShutdownTrigger::ChannelClosed);
        }
        Err(broadcast::error::RecvError::Lagged(_)) => {
            state.on_lagged();
        }
    }
}

/// Upper bound on already-buffered channel events drained before re-evaluating
/// `WatchState`. `PackageChangesWatcher` requests 50 slots, which Tokio rounds
/// to 64; 66 iterations drain a `Lagged` notification, all 64 retained events,
/// and an immediate `Closed` signal while staying below Tokio's 128-poll
/// cooperative budget so a continuous producer on another worker cannot starve
/// shutdown or run dispatch.
const MAX_BUFFERED_DRAIN: usize = 66;

async fn drive_watch_loop<R: WatchRunner>(
    runner: &mut R,
    initial_event: PackageChangeEvent,
    mut events: broadcast::Receiver<PackageChangeEvent>,
    signal_subscriber: SignalSubscriber,
) -> (Option<SubscriberGuard>, Error) {
    let clock_origin = tokio::time::Instant::now();
    let mut state = WatchState::new();
    let mut shutdown_guard = None;
    let signal_fut = signal_subscriber.listen();
    tokio::pin!(signal_fut);
    state.on_event(initial_event, clock_origin.elapsed());

    loop {
        for _ in 0..MAX_BUFFERED_DRAIN {
            if state.is_shutdown() {
                break;
            }
            select! {
                biased;
                guard = &mut signal_fut => {
                    shutdown_guard = guard.ok();
                    state.on_shutdown(ShutdownTrigger::Signal);
                    break;
                }
                event = events.recv() => {
                    record_channel_event(&mut state, event, clock_origin.elapsed());
                }
                () = std::future::ready(()) => break,
            }
        }
        match state.next_action(clock_origin.elapsed()) {
            WatchAction::Shutdown(ShutdownTrigger::Signal) => {
                tracing::info!("shutting down");
                return (shutdown_guard, Error::SignalInterrupt);
            }
            WatchAction::Shutdown(ShutdownTrigger::ChannelClosed) => {
                return (shutdown_guard, Error::PackageChangeClosed);
            }
            WatchAction::WaitForEvent => {
                select! {
                    biased;
                    guard = &mut signal_fut => {
                        shutdown_guard = guard.ok();
                        state.on_shutdown(ShutdownTrigger::Signal);
                    }
                    event = events.recv() => {
                        record_channel_event(&mut state, event, clock_origin.elapsed());
                    }
                }
            }
            WatchAction::WaitUntil(deadline) => {
                select! {
                    biased;
                    guard = &mut signal_fut => {
                        shutdown_guard = guard.ok();
                        state.on_shutdown(ShutdownTrigger::Signal);
                    }
                    event = events.recv() => {
                        record_channel_event(&mut state, event, clock_origin.elapsed());
                    }
                    _ = tokio::time::sleep_until(clock_origin + deadline) => {}
                }
            }
            WatchAction::StartRun(trigger) => {
                let run_future = runner.run_trigger(trigger);
                tokio::pin!(run_future);
                while state.is_run_active() {
                    select! {
                        biased;
                        guard = &mut signal_fut => {
                            shutdown_guard = guard.ok();
                            state.on_shutdown(ShutdownTrigger::Signal);
                            break;
                        }
                        event = events.recv() => {
                            record_channel_event(&mut state, event, clock_origin.elapsed());
                            if state.is_shutdown() {
                                break;
                            }
                        }
                        result = &mut run_future => {
                            state.on_run_completed();
                            if let Err(err) = result {
                                return (shutdown_guard, err);
                            }
                        }
                    }
                }
            }
            WatchAction::WaitForRunOrEvent => {
                unreachable!("StartRun drives the active run until completion or shutdown");
            }
        }
    }
}

impl WatchRunner for WatchClient {
    async fn run_trigger(&mut self, trigger: RunTrigger) -> Result<(), Error> {
        self.dispatch_and_settle(trigger).await
    }
}

impl WatchClient {
    /// `base.managed_environment` is the startup selection; `select_managed`
    /// reselects for each rerun. Managed-tool variables are passed onto each
    /// probe's `Command` rather than written to the process environment.
    #[expect(
        clippy::result_large_err,
        reason = "retain the structured watch-mode error type"
    )]
    pub async fn new(
        base: RunBuilderInput,
        select_managed: ManagedSelector,
        experimental_write_cache: bool,
        telemetry: CommandEventBuilder,
        subscriber: &TurboSubscriber,
        verbosity: u8,
        global_warning: Option<String>,
    ) -> Result<Self, Error> {
        let signal = get_signal()?;
        let handler = SignalHandler::new(signal);

        let standard_config_path = resolve_turbo_config_path(&base.repo_root)?;

        let custom_turbo_json_path =
            if base.opts.repo_opts.root_turbo_json_path != standard_config_path {
                tracing::info!(
                    "Using custom turbo.json path: {} (standard: {})",
                    base.opts.repo_opts.root_turbo_json_path,
                    standard_config_path
                );
                Some(base.opts.repo_opts.root_turbo_json_path.clone())
            } else {
                None
            };

        let watching = WatchStack::start(
            base.repo_root.clone(),
            base.opts.repo_opts.allow_no_package_manager,
            base.opts.scm_options(),
            true,
        )?;
        let source = watching.source();
        source.ready().await?;
        let glob_watcher = watching.glob_watcher().cloned().ok_or_else(|| {
            turborepo_filewatch::WatchError::Setup(
                "watch stack did not start the output watcher".to_string(),
            )
        })?;
        let probe_env = match &base.managed_environment {
            Some(tools) => tools.probe_env().map_err(run::Error::ManagedTools)?,
            None => turborepo_repository::toolchain::ProbeEnv::default(),
        };
        let graph_features =
            turborepo_ecosystems::repository_loader::RepositoryLoader::new(&base.opts.future_flags)
                .with_probe_env(probe_env);
        let package_changes_watcher = PackageChangesWatcher::new(
            base.repo_root.clone(),
            source,
            watching.package_watcher().watch_discovery(),
            watching.hash_watcher().clone(),
            custom_turbo_json_path,
            base.opts.run_opts.single_package,
            base.opts.repo_opts.allow_no_package_manager,
            graph_features,
        );

        let package_change_events = package_changes_watcher.package_changes().await;

        let output_watcher: Arc<dyn OutputWatcher> =
            Arc::new(InProcessOutputWatcher { glob_watcher });

        let new_base = watch_builder_input(
            &base,
            experimental_write_cache,
            base.managed_environment.clone(),
        );
        let run_builder = RunBuilder::new(new_base, None)?
            .with_output_watcher(output_watcher.clone())
            .with_complete_graph();
        let mut frontend = RunFrontend::new(&base, subscriber, verbosity, global_warning);

        let (run, _analytics) = run_builder.build(&handler, telemetry.clone()).await?;
        let workspace = run.workspace().clone();
        let session = run.session().clone();
        let remote_cache_status = run.remote_cache_status();
        let run = Arc::new(run);

        let watched_packages = run.get_relevant_packages();
        frontend.start(&run).await?;

        Ok(Self {
            base,
            run,
            workspace,
            session,
            remote_cache_status,
            select_managed,
            watched_packages,
            _watching: watching,
            _package_changes_watcher: package_changes_watcher,
            output_watcher,
            package_change_events,
            handler,
            shutdown_guard: None,
            telemetry,
            experimental_write_cache,
            lifecycle: WatchRunLifecycle::new(),
            frontend,
        })
    }

    #[expect(
        clippy::result_large_err,
        reason = "retain the structured watch-mode error type"
    )]
    pub async fn start(&mut self) -> Result<(), Error> {
        let mut events =
            std::mem::replace(&mut self.package_change_events, broadcast::channel(1).1);

        const STARTUP_ATTEMPT: Duration = Duration::from_secs(10);
        let startup_cap = Duration::from_secs(startup_timeout_secs());
        let started = std::time::Instant::now();
        let mut warned = false;
        let initial_event = loop {
            match tokio::time::timeout(STARTUP_ATTEMPT, events.recv()).await {
                Ok(Ok(event)) => break event,
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    return Err(Error::PackageChangeClosed);
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                    return Err(Error::PackageChangeLagged);
                }
                Err(_) => {
                    if started.elapsed() >= startup_cap {
                        return Err(Error::FileWatchingTimeout(
                            startup_cap.as_secs(),
                            slowest_files_hint(&self._watching.hash_watcher().slowest_files()),
                        ));
                    }
                    if !warned {
                        warned = true;
                        turborepo_log::warn(
                            turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
                            format!(
                                "File watcher still initializing after {}s, likely a large file \
                                 is slowing the initial hash.{}\nRetrying...",
                                STARTUP_ATTEMPT.as_secs(),
                                slowest_files_hint(&self._watching.hash_watcher().slowest_files())
                            ),
                        )
                        .emit();
                    }
                }
            }
        };

        let signal_subscriber = self.handler.subscribe().ok_or(Error::NoSignalHandler)?;
        let (shutdown_guard, error) =
            drive_watch_loop(self, initial_event, events, signal_subscriber).await;
        self.shutdown_guard = shutdown_guard;
        Err(error)
    }

    fn plan_rerun(&self, trigger: RunTrigger) -> RerunPlan {
        let selection = WatchTaskSelection {
            engine: self.run.engine(),
            graph: self.run.pkg_dep_graph(),
            repo_root: self.run.repo_root(),
            global_deps: self.run.root_turbo_json().global_deps_for_hash(),
            task_inputs: self.run.opts().future_flags.watch_using_task_inputs,
        };
        plan_rerun(
            trigger,
            &selection,
            &self.watched_packages,
            self.workspace
                .pkg_dep_graph
                .javascript()
                .package_manager()
                .map(|pm| pm.lockfile_name()),
            &self.workspace.pkg_dep_graph.active_watch_spec(),
        )
    }

    #[expect(
        clippy::result_large_err,
        reason = "retain the structured watch-mode error type"
    )]
    async fn dispatch_and_settle(&mut self, trigger: RunTrigger) -> Result<(), Error> {
        let plan = self.plan_rerun(trigger);
        debug!(?plan, "processing watch rerun plan");
        match &plan {
            RerunPlan::Partial { stoppable_ids, .. } => {
                self.lifecycle
                    .stop_tasks(|stopper| async move {
                        stopper.stop_tasks(stoppable_ids).await;
                    })
                    .await;
            }
            RerunPlan::Rediscover => {
                self.lifecycle
                    .stop_for_rediscovery(|stopper| async move { stopper.stop().await })
                    .await;
            }
        }

        let new_run = self.execute_plan(plan).await?;
        self.lifecycle.push(new_run);

        debug!(
            active_runs = self.lifecycle.active_runs.len(),
            "waiting for runs to complete"
        );
        for error in self.lifecycle.settle_completed().await {
            turborepo_log::error(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
                error.to_string(),
            )
            .emit();
        }
        debug!("all runs completed, ready for next event");
        Ok(())
    }

    pub async fn shutdown(&mut self) {
        let force_shutdown_timeout = Run::force_shutdown_timeout();
        let graceful_shutdown = self.handler.shutdown_reason() == Some(ShutdownReason::Signal);
        if graceful_shutdown {
            self.run
                .emit_shutdown_started_once_for_run(force_shutdown_timeout);
        }

        let handler = self.handler.clone();
        let stoppers = self
            .lifecycle
            .drain_for_shutdown(|stopper| {
                let handler = handler.clone();
                async move {
                    if graceful_shutdown {
                        stopper
                            .shutdown(force_shutdown_timeout, Some(handler.subscribe_signals()))
                            .await;
                    } else {
                        stopper.stop().await;
                    }
                }
            })
            .await;

        if stoppers
            .iter()
            .any(|stopper| stopper.cache_writes_enabled())
        {
            turborepo_log::info(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Cache),
                "Finishing writing to cache...",
            )
            .emit();
        }

        for stopper in &stoppers {
            stopper
                .shutdown_cache(
                    self.handler.shutdown_reason(),
                    force_shutdown_timeout,
                    Some(self.handler.subscribe_signals()),
                )
                .await;
        }

        self.frontend.finish().await;
        self.shutdown_guard.take();
    }

    #[expect(
        clippy::result_large_err,
        reason = "retain the structured watch-mode error type"
    )]
    fn reselect_managed(&self) -> Result<Option<Arc<run::ManagedRun>>, Error> {
        let current = (self.select_managed)()?;
        if managed_identity(current.as_ref())
            != managed_identity(self.base.managed_environment.as_ref())
        {
            return Err(Error::ManagedToolsChanged);
        }
        Ok(current)
    }

    #[expect(
        clippy::result_large_err,
        reason = "retain the structured watch-mode error type"
    )]
    async fn execute_plan(&mut self, plan: RerunPlan) -> Result<RunHandle<run::RunStopper>, Error> {
        trace!("handling watch rerun plan: {plan:?}");
        match plan {
            RerunPlan::Partial {
                entrypoint_packages,
                changed_files,
                invalidate_package_graph,
                ..
            } => {
                let new_base = watch_builder_input(
                    &self.base,
                    self.experimental_write_cache,
                    self.reselect_managed()?,
                );
                let telemetry = self.telemetry.clone();

                if invalidate_package_graph {
                    let workspace = RunBuilder::new(new_base.clone(), None)?
                        .with_complete_graph()
                        .discover_workspace(telemetry.clone())
                        .await?;
                    self.workspace = workspace;
                }

                let run_builder = RunBuilder::new(new_base, None)?
                    .with_output_watcher(self.output_watcher.clone())
                    .with_entrypoint_packages(entrypoint_packages)
                    .with_changed_files(changed_files);
                let run = run_builder
                    .build_on_workspace(
                        &self.workspace,
                        &self.session,
                        self.remote_cache_status,
                        &self.handler,
                        telemetry,
                    )
                    .await?;

                let task_names = run.engine().tasks_with_command(run.pkg_dep_graph());
                if task_names.is_empty() {
                    tracing::debug!("no executable tasks after filtering, skipping run");
                    return Ok(RunHandle {
                        stopper: run.stopper(),
                        run_task: tokio::spawn(async { Ok(0) }),
                    });
                }

                announce_task_list(turborepo_log::TaskEvent::Restarted { tasks: task_names });

                let ui_sender = self.frontend.ui_sender();
                Ok(RunHandle {
                    stopper: run.stopper(),
                    run_task: tokio::spawn(async move { run.run(ui_sender, true).await }),
                })
            }
            RerunPlan::Rediscover => {
                let new_base = watch_builder_input(
                    &self.base,
                    self.experimental_write_cache,
                    self.reselect_managed()?,
                );
                let telemetry = self.telemetry.clone();

                let workspace = RunBuilder::new(new_base.clone(), None)?
                    .with_complete_graph()
                    .discover_workspace(telemetry.clone())
                    .await?;
                self.workspace = workspace;

                let run_builder = RunBuilder::new(new_base, None)?
                    .with_output_watcher(self.output_watcher.clone());
                let run = run_builder
                    .build_on_workspace(
                        &self.workspace,
                        &self.session,
                        self.remote_cache_status,
                        &self.handler,
                        telemetry,
                    )
                    .await?;
                self.run = Arc::new(run);

                self.watched_packages = self.run.get_relevant_packages();

                let task_names = self
                    .run
                    .engine()
                    .tasks_with_command(self.run.pkg_dep_graph());
                announce_task_list(turborepo_log::TaskEvent::Planned { tasks: task_names });

                let ui_sender = self.frontend.ui_sender();
                let run = self.run.clone();
                Ok(RunHandle {
                    stopper: run.stopper(),
                    run_task: tokio::spawn(async move { run.run(ui_sender, true).await }),
                })
            }
        }
    }
}

#[cfg(test)]
mod coordinator_tests;

#[cfg(test)]
mod impacted_selection_tests;
#[cfg(test)]
mod watch_events_tests;

#[cfg(test)]
mod test {
    use std::{
        collections::HashSet,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use tokio::sync::{broadcast, mpsc, oneshot};
    use turbopath::AnchoredSystemPathBuf;
    use turborepo_repository::{package_graph::PackageName, toolchain::WatchSpec};
    use turborepo_repository_watcher::PackageChangeEvent;
    use turborepo_signals::{SignalHandler, listeners::get_signal};

    use super::{
        Error, RunHandle, RunTrigger, WatchRunLifecycle, WatchRunner, drive_watch_loop,
        state::package_graph_invalidated,
    };

    fn make_package_changed_with_files(name: &str, files: &[&str]) -> PackageChangeEvent {
        PackageChangeEvent::Package {
            name: PackageName::from(name),
            changed_files: Arc::new(
                files
                    .iter()
                    .map(|f| AnchoredSystemPathBuf::try_from(*f).unwrap())
                    .collect(),
            ),
        }
    }

    fn make_rediscover() -> PackageChangeEvent {
        PackageChangeEvent::Rediscover
    }

    #[derive(Clone)]
    struct RecordingStopper {
        name: &'static str,
        events: Arc<Mutex<Vec<String>>>,
        completion: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    }

    impl RecordingStopper {
        fn record(&self, action: &str) {
            self.events
                .lock()
                .unwrap()
                .push(format!("{}:{action}", self.name));
        }

        fn complete(&self) {
            if let Some(completion) = self.completion.lock().unwrap().take() {
                completion.send(()).unwrap();
            }
        }

        async fn stop(&self, action: &str) {
            self.record(action);
            self.complete();
            tokio::task::yield_now().await;
        }
    }

    fn recording_run(
        name: &'static str,
        events: &Arc<Mutex<Vec<String>>>,
    ) -> (RunHandle<RecordingStopper>, RecordingStopper) {
        let (completion, done) = oneshot::channel();
        let stopper = RecordingStopper {
            name,
            events: events.clone(),
            completion: Arc::new(Mutex::new(Some(completion))),
        };
        let recorded = events.clone();
        let run_task = tokio::spawn(async move {
            done.await.expect("run must be completed or stopped");
            recorded.lock().unwrap().push(format!("{name}:joined"));
            Ok(0)
        });
        (
            RunHandle {
                stopper: stopper.clone(),
                run_task,
            },
            stopper,
        )
    }

    #[tokio::test]
    async fn lifecycle_retains_completed_stoppers_until_rediscovery() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut lifecycle = WatchRunLifecycle::new();
        let (completed, done) = recording_run("completed", &events);
        lifecycle.push(completed);
        done.complete();
        lifecycle.settle_completed().await;
        assert!(lifecycle.active_runs.is_empty());
        assert_eq!(lifecycle.background_stoppers.len(), 1);
        lifecycle.settle_completed().await;
        assert_eq!(
            lifecycle.background_stoppers.len(),
            1,
            "no duplicate stoppers"
        );

        let (active, _) = recording_run("active", &events);
        lifecycle.push(active);
        lifecycle
            .stop_tasks(|stopper| async move { stopper.record("stop_tasks") })
            .await;
        assert_eq!(
            events.lock().unwrap().as_slice(),
            [
                "completed:joined",
                "active:stop_tasks",
                "completed:stop_tasks"
            ]
        );
        lifecycle
            .stop_for_rediscovery(|stopper| async move { stopper.stop("rediscover").await })
            .await;
        assert!(lifecycle.active_runs.is_empty());
        assert!(lifecycle.background_stoppers.is_empty());
        assert_eq!(
            events.lock().unwrap().as_slice(),
            [
                "completed:joined",
                "active:stop_tasks",
                "completed:stop_tasks",
                "completed:rediscover",
                "active:rediscover",
                "active:joined",
            ]
        );
        let (restarted, done) = recording_run("restart", &events);
        lifecycle.push(restarted);
        done.complete();
        lifecycle.settle_completed().await;
        assert_eq!(lifecycle.background_stoppers.len(), 1);
        assert_eq!(events.lock().unwrap().last().unwrap(), "restart:joined");
    }

    #[tokio::test]
    async fn lifecycle_returns_failed_runs_for_reporting() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut lifecycle = WatchRunLifecycle::new();
        let (succeeded, done) = recording_run("succeeded", &events);
        lifecycle.push(succeeded);
        done.complete();
        lifecycle.push(RunHandle {
            stopper: RecordingStopper {
                name: "failed",
                events: events.clone(),
                completion: Arc::new(Mutex::new(None)),
            },
            run_task: tokio::spawn(async {
                Err(turborepo_run::Error::ManagedTools(
                    turborepo_run::ManagedError::SetupRequired,
                ))
            }),
        });
        let failures: Vec<_> = lifecycle
            .settle_completed()
            .await
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            failures,
            ["managed setup validation failed: run turbo setup"]
        );
        assert!(lifecycle.active_runs.is_empty());
        assert_eq!(lifecycle.background_stoppers.len(), 2);
    }

    #[tokio::test]
    async fn lifecycle_shutdown_joins_before_returning_cache_owners() {
        for graceful in [true, false] {
            let events = Arc::new(Mutex::new(Vec::new()));
            let mut lifecycle = WatchRunLifecycle::new();
            let (finished, done) = recording_run("finished", &events);
            lifecycle.push(finished);
            done.complete();
            lifecycle.settle_completed().await;
            let (active, _) = recording_run("active", &events);
            lifecycle.push(active);
            let stoppers = lifecycle
                .drain_for_shutdown(|stopper| async move {
                    stopper
                        .stop(if graceful { "graceful" } else { "forced" })
                        .await;
                })
                .await;
            assert_eq!(stoppers.len(), 2);
            assert!(lifecycle.active_runs.is_empty());
            assert!(lifecycle.background_stoppers.is_empty());
            for stopper in &stoppers {
                stopper.record("cache_cleanup");
            }
            let action = if graceful { "graceful" } else { "forced" };
            assert_eq!(
                events.lock().unwrap().as_slice(),
                [
                    "finished:joined".to_string(),
                    format!("finished:{action}"),
                    format!("active:{action}"),
                    "active:joined".to_string(),
                    "finished:cache_cleanup".to_string(),
                    "active:cache_cleanup".to_string(),
                ]
            );
        }
    }

    #[tokio::test]
    async fn lifecycle_settle_cancellation_does_not_double_await_or_drop_stoppers() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut lifecycle = WatchRunLifecycle::new();
        let (first, finish_first) = recording_run("first", &events);
        let (second, _finish_second) = recording_run("second", &events);
        lifecycle.push(first);
        lifecycle.push(second);
        finish_first.complete();

        {
            let settle = lifecycle.settle_completed();
            tokio::pin!(settle);
            for _ in 0..10 {
                let polled =
                    std::future::poll_fn(|cx| std::task::Poll::Ready(settle.as_mut().poll(cx)))
                        .await;
                assert!(polled.is_pending());
                if events.lock().unwrap().iter().any(|e| e == "first:joined") {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }

        assert_eq!(lifecycle.active_runs.len(), 1);
        assert_eq!(lifecycle.background_stoppers.len(), 1);

        let stoppers = lifecycle
            .drain_for_shutdown(|stopper| async move { stopper.stop("shutdown").await })
            .await;
        assert_eq!(stoppers.len(), 2);
        assert!(lifecycle.active_runs.is_empty());
        assert!(lifecycle.background_stoppers.is_empty());
        assert_eq!(
            events.lock().unwrap().as_slice(),
            [
                "first:joined",
                "first:shutdown",
                "second:shutdown",
                "second:joined",
            ]
        );
    }

    struct ControlledRunner {
        started: mpsc::UnboundedSender<(RunTrigger, oneshot::Sender<Result<(), Error>>)>,
    }

    impl WatchRunner for ControlledRunner {
        async fn run_trigger(&mut self, trigger: RunTrigger) -> Result<(), Error> {
            let (done_tx, done_rx) = oneshot::channel();
            self.started
                .send((trigger, done_tx))
                .expect("test receiver must outlive watch loop");
            done_rx.await.expect("test must release or cancel run")
        }
    }

    #[tokio::test(start_paused = true)]
    async fn watch_loop_retains_edits_arriving_during_active_run_and_reruns() {
        let (tx, rx) = broadcast::channel(16);
        let handler = SignalHandler::new(get_signal().unwrap());
        let subscriber = handler.subscribe().unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut runner = ControlledRunner {
            started: started_tx,
        };

        let loop_task = tokio::spawn(async move {
            drive_watch_loop(&mut runner, make_rediscover(), rx, subscriber).await
        });

        let (first_trigger, finish_first) = started_rx.recv().await.unwrap();
        assert_eq!(first_trigger, RunTrigger::Rediscover);

        tx.send(make_package_changed_with_files("web", &["apps/web/a.ts"]))
            .unwrap();
        tokio::time::advance(Duration::from_millis(50)).await;
        tx.send(make_package_changed_with_files("ui", &["packages/ui/b.ts"]))
            .unwrap();
        tokio::task::yield_now().await;
        assert!(started_rx.try_recv().is_err(), "no overlapping run");

        finish_first.send(Ok(())).unwrap();
        tokio::time::advance(Duration::from_millis(200)).await;

        let (second_trigger, finish_second) = started_rx.recv().await.unwrap();
        assert_eq!(
            second_trigger,
            RunTrigger::Partial {
                packages: [PackageName::from("web"), PackageName::from("ui")].into(),
                changed_files: files(&["apps/web/a.ts", "packages/ui/b.ts"]),
            }
        );
        finish_second.send(Ok(())).unwrap();

        drop(tx);
        let (guard, err) = loop_task.await.unwrap();
        assert!(guard.is_none());
        assert!(matches!(err, Error::PackageChangeClosed));
    }

    #[tokio::test(start_paused = true)]
    async fn watch_loop_rediscover_and_lag_supersede_partial_edits_mid_run() {
        let (tx, rx) = broadcast::channel(1);
        let handler = SignalHandler::new(get_signal().unwrap());
        let subscriber = handler.subscribe().unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut runner = ControlledRunner {
            started: started_tx,
        };

        let loop_task = tokio::spawn(async move {
            drive_watch_loop(&mut runner, make_rediscover(), rx, subscriber).await
        });

        let (first_trigger, finish_first) = started_rx.recv().await.unwrap();
        assert_eq!(first_trigger, RunTrigger::Rediscover);

        tx.send(make_package_changed_with_files("web", &["apps/web/a.ts"]))
            .unwrap();
        tokio::task::yield_now().await;
        tx.send(make_rediscover()).unwrap();
        tokio::task::yield_now().await;
        tx.send(make_package_changed_with_files(
            "py-app",
            &["apps/py/main.py"],
        ))
        .unwrap();
        tokio::task::yield_now().await;

        let completed_at = tokio::time::Instant::now();
        finish_first.send(Ok(())).unwrap();
        let (second_trigger, finish_second) = started_rx.recv().await.unwrap();
        assert_eq!(second_trigger, RunTrigger::Rediscover);
        assert_eq!(
            tokio::time::Instant::now(),
            completed_at,
            "rediscover must not wait for the quiet window"
        );

        tx.send(make_package_changed_with_files("a", &["a.ts"]))
            .unwrap();
        tx.send(make_package_changed_with_files("b", &["b.ts"]))
            .unwrap();
        tokio::task::yield_now().await;

        finish_second.send(Ok(())).unwrap();
        let (third_trigger, finish_third) = started_rx.recv().await.unwrap();
        assert_eq!(third_trigger, RunTrigger::Rediscover);
        finish_third.send(Ok(())).unwrap();

        drop(tx);
        let (_, err) = loop_task.await.unwrap();
        assert!(matches!(err, Error::PackageChangeClosed));
    }

    #[tokio::test]
    async fn watch_loop_signal_cancels_active_run_and_captures_guard() {
        let (_tx, rx) = broadcast::channel(4);
        let handler = SignalHandler::new(get_signal().unwrap());
        let subscriber = handler.subscribe().unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut runner = ControlledRunner {
            started: started_tx,
        };

        let loop_task = tokio::spawn(async move {
            drive_watch_loop(&mut runner, make_rediscover(), rx, subscriber).await
        });

        let (trigger, finish_run) = started_rx.recv().await.unwrap();
        assert_eq!(trigger, RunTrigger::Rediscover);

        handler.notify_signal();
        let (guard, err) = loop_task.await.unwrap();
        assert!(guard.is_some());
        assert!(matches!(err, Error::SignalInterrupt));
        assert!(
            finish_run.is_closed(),
            "in-flight run future must be dropped on signal cancellation"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn watch_loop_coalesces_buffered_rediscover_into_initial_run() {
        let (tx, rx) = broadcast::channel(4);
        tx.send(make_rediscover()).unwrap();
        tx.send(make_package_changed_with_files("web", &["apps/web/a.ts"]))
            .unwrap();

        let handler = SignalHandler::new(get_signal().unwrap());
        let subscriber = handler.subscribe().unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut runner = ControlledRunner {
            started: started_tx,
        };

        let loop_task = tokio::spawn(async move {
            drive_watch_loop(&mut runner, make_rediscover(), rx, subscriber).await
        });

        let (first_trigger, finish_first) = started_rx.recv().await.unwrap();
        assert_eq!(first_trigger, RunTrigger::Rediscover);
        finish_first.send(Ok(())).unwrap();

        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert!(
            started_rx.try_recv().is_err(),
            "buffered rediscover and package edits must coalesce into the initial run"
        );

        drop(tx);
        let (guard, err) = loop_task.await.unwrap();
        assert!(guard.is_none());
        assert!(matches!(err, Error::PackageChangeClosed));
    }

    #[tokio::test]
    async fn watch_loop_honors_pending_signal_before_initial_run() {
        let (tx, rx) = broadcast::channel(4);
        tx.send(make_rediscover()).unwrap();
        drop(tx);

        let handler = SignalHandler::new(get_signal().unwrap());
        let subscriber = handler.subscribe().unwrap();
        let signal_delivered = handler.subscribe().unwrap();
        handler.notify_signal();
        let _delivered_guard = signal_delivered.listen().await.unwrap();

        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut runner = ControlledRunner {
            started: started_tx,
        };

        let (guard, err) = drive_watch_loop(&mut runner, make_rediscover(), rx, subscriber).await;
        assert!(guard.is_some());
        assert!(matches!(err, Error::SignalInterrupt));
        assert!(
            started_rx.try_recv().is_err(),
            "pending signal must prevent starting a new run"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn watch_loop_coalesces_lagged_full_buffer_into_single_run() {
        // Matches PackageChangesWatcher's requested capacity (50), which Tokio
        // rounds up to 64 retained slots.
        let (tx, rx) = broadcast::channel(50);
        for i in 0..69 {
            tx.send(make_package_changed_with_files(
                "web",
                &[&format!("apps/web/file-{i}.ts")],
            ))
            .unwrap();
        }
        tx.send(make_rediscover()).unwrap();

        let handler = SignalHandler::new(get_signal().unwrap());
        let subscriber = handler.subscribe().unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut runner = ControlledRunner {
            started: started_tx,
        };

        let loop_task = tokio::spawn(async move {
            drive_watch_loop(&mut runner, make_rediscover(), rx, subscriber).await
        });

        let (first_trigger, finish_first) = started_rx.recv().await.unwrap();
        assert_eq!(first_trigger, RunTrigger::Rediscover);
        finish_first.send(Ok(())).unwrap();

        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert!(
            started_rx.try_recv().is_err(),
            "lagged notification and all 64 retained events must coalesce into the initial run"
        );

        drop(tx);
        let (guard, err) = loop_task.await.unwrap();
        assert!(guard.is_none());
        assert!(matches!(err, Error::PackageChangeClosed));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watch_loop_cancels_promptly_under_sustained_event_flood() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (tx, rx) = broadcast::channel(16);
        let handler = SignalHandler::new(get_signal().unwrap());
        let subscriber = handler.subscribe().unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut runner = ControlledRunner {
            started: started_tx,
        };

        let keep_flooding = Arc::new(AtomicBool::new(true));
        let producer_flag = keep_flooding.clone();
        let producer = std::thread::spawn(move || {
            let event = make_package_changed_with_files("web", &["apps/web/a.ts"]);
            while producer_flag.load(Ordering::Relaxed) {
                let _ = tx.send(event.clone());
            }
        });

        let loop_task = tokio::spawn(async move {
            drive_watch_loop(&mut runner, make_rediscover(), rx, subscriber).await
        });

        let (first_trigger, _finish_first) = started_rx.recv().await.unwrap();
        assert_eq!(first_trigger, RunTrigger::Rediscover);

        handler.notify_signal();
        let outcome = tokio::time::timeout(Duration::from_secs(5), loop_task).await;
        keep_flooding.store(false, Ordering::Relaxed);
        producer.join().unwrap();

        let (guard, err) = outcome
            .expect("signal must preempt sustained event flood")
            .unwrap();
        assert!(guard.is_some());
        assert!(matches!(err, Error::SignalInterrupt));
    }

    #[tokio::test]
    async fn watch_loop_channel_close_cancels_active_run() {
        let (tx, rx) = broadcast::channel(4);
        let handler = SignalHandler::new(get_signal().unwrap());
        let subscriber = handler.subscribe().unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut runner = ControlledRunner {
            started: started_tx,
        };

        let loop_task = tokio::spawn(async move {
            drive_watch_loop(&mut runner, make_rediscover(), rx, subscriber).await
        });

        let (trigger, finish_run) = started_rx.recv().await.unwrap();
        assert_eq!(trigger, RunTrigger::Rediscover);

        drop(tx);
        let (guard, err) = loop_task.await.unwrap();
        assert!(guard.is_none());
        assert!(matches!(err, Error::PackageChangeClosed));
        assert!(
            finish_run.is_closed(),
            "in-flight run future must be dropped when event channel closes"
        );
    }

    fn files(paths: &[&str]) -> HashSet<AnchoredSystemPathBuf> {
        paths
            .iter()
            .map(|f| AnchoredSystemPathBuf::try_from(*f).unwrap())
            .collect()
    }

    #[test]
    fn graph_reused_for_source_file_changes() {
        let changed = files(&["packages/foo/src/index.ts", "packages/foo/README.md"]);
        assert!(!package_graph_invalidated(
            &changed,
            Some("pnpm-lock.yaml"),
            &WatchSpec::default()
        ));
    }

    #[test]
    fn graph_invalidated_by_manifest_changes() {
        for path in [
            "package.json",
            "packages/foo/package.json",
            "packages/foo/package.jsonc",
        ] {
            let changed = files(&[path, "packages/foo/src/index.ts"]);
            assert!(
                package_graph_invalidated(&changed, Some("pnpm-lock.yaml"), &WatchSpec::default()),
                "{path} must invalidate the cached package graph"
            );
        }
    }

    #[test]
    fn graph_invalidated_by_lockfile_and_workspace_definition() {
        assert!(package_graph_invalidated(
            &files(&["pnpm-lock.yaml"]),
            Some("pnpm-lock.yaml"),
            &WatchSpec::default()
        ));
        assert!(!package_graph_invalidated(
            &files(&["pnpm-lock.yaml"]),
            Some("yarn.lock"),
            &WatchSpec::default()
        ));
        assert!(package_graph_invalidated(
            &files(&["pnpm-workspace.yaml"]),
            Some("pnpm-lock.yaml"),
            &WatchSpec::default()
        ));
    }

    #[test]
    fn graph_invalidated_by_toolchain_definition_files() {
        let watch_spec = WatchSpec {
            definition_file_names: vec!["Cargo.toml".to_string()],
            definition_paths: vec!["Cargo.lock".to_string()],
            ..Default::default()
        };
        assert!(package_graph_invalidated(
            &files(&["crates/foo/Cargo.toml"]),
            None,
            &watch_spec
        ));
        assert!(package_graph_invalidated(
            &files(&["Cargo.lock"]),
            None,
            &watch_spec
        ));
        assert!(!package_graph_invalidated(
            &files(&["crates/foo/src/lib.rs"]),
            None,
            &watch_spec
        ));
    }

    #[test]
    fn graph_reused_when_turbo_json_changes() {
        let changed = files(&["packages/foo/turbo.json"]);
        assert!(!package_graph_invalidated(
            &changed,
            Some("pnpm-lock.yaml"),
            &WatchSpec::default()
        ));
    }

    #[test]
    fn startup_failure_diagnostic_uses_concrete_watcher_cause() {
        let error = super::Error::FileWatcherStartup(turborepo_filewatch::SubscribeError::Startup(
            Arc::new(turborepo_filewatch::WatchError::Setup(
                "FSEventStreamStart failed".to_string(),
            )),
        ))
        .to_string();

        assert!(error.contains("FSEventStreamStart failed"));
        assert!(!error.contains("Package change channel closed"));
    }

    #[test]
    fn slowest_files_hint_empty_when_nothing_recorded() {
        assert_eq!(super::slowest_files_hint(&[]), "");
    }

    #[test]
    fn slowest_files_hint_lists_files_and_flags_in_flight() {
        use std::time::Duration;

        use turbopath::RelativeUnixPathBuf;
        use turborepo_scm::SlowestFile;

        fn path(s: &str) -> RelativeUnixPathBuf {
            RelativeUnixPathBuf::new(s).unwrap()
        }

        let files = vec![
            SlowestFile {
                path: path("big.tmp"),
                duration: Duration::from_millis(12300),
                in_flight: true,
            },
            SlowestFile {
                path: path("bar"),
                duration: Duration::from_millis(4100),
                in_flight: false,
            },
        ];
        let hint = super::slowest_files_hint(&files);
        assert!(hint.contains("big.tmp"), "got: {hint}");
        assert!(hint.contains("still hashing"), "got: {hint}");
        assert!(hint.contains("bar"), "got: {hint}");
        assert!(hint.contains("12.3s"), "got: {hint}");
        assert!(
            hint.lines()
                .any(|l| l.contains("big.tmp") && !l.contains("bar")),
            "files should be on separate lines, got: {hint:?}"
        );
        assert!(
            hint.lines()
                .any(|l| l.contains("bar") && !l.contains("big.tmp")),
            "files should be on separate lines, got: {hint:?}"
        );
    }
}
