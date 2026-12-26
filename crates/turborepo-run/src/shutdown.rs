//! Graceful shutdown: forced-shutdown waits, signal subscribers, and the
//! handle watch mode uses to stop a run.

use std::{
    future::Future,
    io::IsTerminal,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::{pin, select};
use tracing::{debug, info, warn};
use turborepo_process::ProcessManager;
use turborepo_run_cache::RunCache;
use turborepo_signals::ShutdownReason;
use turborepo_style::LIGHT_GREY;

use crate::{Run, microfrontends_proxy::ProxyInterrupt};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForceShutdownReason {
    Signal,
    Timeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheShutdownOutcome {
    Complete,
    ForcedShutdown,
}

const SLOW_SHUTDOWN_STATUS_INTERVAL: Duration = Duration::from_secs(2);

impl Run {
    fn shutdown_started_message(force_shutdown_timeout: Option<Duration>) -> String {
        #[cfg(windows)]
        let message = {
            let _ = force_shutdown_timeout;
            "Shutting down Turborepo tasks..."
        };

        #[cfg(not(windows))]
        let message = match force_shutdown_timeout {
            Some(_) => "Shutting down Turborepo tasks...",
            None => " - Shutting down Turborepo tasks...Press CTRL+C again to exit forcefully.",
        };

        LIGHT_GREY.apply_to(message).to_string()
    }

    pub fn force_shutdown_timeout() -> Option<Duration> {
        (!std::io::stdin().is_terminal()).then_some(Duration::from_secs(10))
    }

    fn emit_shutdown_started(force_shutdown_timeout: Option<Duration>) {
        turborepo_log::info(
            turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
            Self::shutdown_started_message(force_shutdown_timeout),
        )
        .emit();
    }

    pub(crate) fn emit_shutdown_started_once(
        shutdown_started_emitted: &AtomicBool,
        force_shutdown_timeout: Option<Duration>,
    ) {
        if shutdown_started_emitted
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            Self::emit_shutdown_started(force_shutdown_timeout);
        }
    }

    pub fn emit_shutdown_started_once_for_run(&self, force_shutdown_timeout: Option<Duration>) {
        Self::emit_shutdown_started_once(
            self.services.shutdown_started_emitted.as_ref(),
            force_shutdown_timeout,
        );
    }

    /// Returns a handle that can be used to stop a run
    pub fn stopper(&self) -> RunStopper {
        RunStopper {
            manager: self.services.processes.clone(),
            run_cache: self.session.run_cache().clone(),
            skip_cache_writes: self.plan.opts.cache_opts.cache.skip_writes(),
        }
    }

    fn emit_shutdown_status(task_names: &[String]) {
        if task_names.is_empty() {
            return;
        }

        let task_description = match task_names.len() {
            1 => "1 task".to_string(),
            count => format!("{count} tasks"),
        };
        turborepo_log::info(
            turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
            LIGHT_GREY
                .apply_to(format!("{task_description} shutting down..."))
                .to_string(),
        )
        .emit();
    }

    fn emit_force_shutdown_message(
        reason: ForceShutdownReason,
        is_interactive: bool,
        task_names: &[String],
    ) {
        let message = match (reason, task_names.is_empty()) {
            (ForceShutdownReason::Signal, false) if is_interactive => {
                format!(" - Force killed Turborepo tasks: {}", task_names.join(", "))
            }
            (ForceShutdownReason::Signal, false) => {
                format!("Force killed Turborepo tasks: {}", task_names.join(", "))
            }
            (ForceShutdownReason::Timeout, false) => format!(
                "Graceful shutdown timed out. Force killed Turborepo tasks: {}",
                task_names.join(", ")
            ),
            (ForceShutdownReason::Signal, true) if is_interactive => {
                " - Force killed remaining Turborepo tasks...".to_string()
            }
            (ForceShutdownReason::Signal, true) => {
                "Force killed remaining Turborepo tasks...".to_string()
            }
            (ForceShutdownReason::Timeout, true) => {
                "Graceful shutdown timed out. Force killed remaining Turborepo tasks...".to_string()
            }
        };
        turborepo_log::info(
            turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
            LIGHT_GREY.apply_to(message).to_string(),
        )
        .emit();
    }

    async fn wait_for_forced_shutdown(
        force_shutdown_timeout: Option<Duration>,
        signals: Option<tokio::sync::watch::Receiver<u64>>,
    ) -> ForceShutdownReason {
        let signal = async move {
            let Some(mut signals) = signals else {
                std::future::pending::<()>().await;
                return;
            };

            loop {
                if *signals.borrow_and_update() > 1 {
                    return;
                }
                if signals.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        pin!(signal);

        match force_shutdown_timeout {
            Some(timeout) => {
                select! {
                    _ = tokio::time::sleep(timeout) => ForceShutdownReason::Timeout,
                    _ = &mut signal => ForceShutdownReason::Signal,
                }
            }
            None => {
                signal.await;
                ForceShutdownReason::Signal
            }
        }
    }

    async fn wait_for_cache_shutdown<FClosed, FProgress>(
        shutdown_reason: Option<ShutdownReason>,
        force_shutdown_timeout: Option<Duration>,
        signals: Option<tokio::sync::watch::Receiver<u64>>,
        closed: FClosed,
        progress: FProgress,
    ) -> CacheShutdownOutcome
    where
        FClosed: Future<Output = ()> + Send,
        FProgress: Future<Output = ()> + Send,
    {
        if shutdown_reason == Some(ShutdownReason::Signal) {
            select! {
                _ = closed => CacheShutdownOutcome::Complete,
                _ = progress => CacheShutdownOutcome::Complete,
                _ = Self::wait_for_forced_shutdown(force_shutdown_timeout, signals) => {
                    CacheShutdownOutcome::ForcedShutdown
                }
            }
        } else {
            select! {
                _ = closed => CacheShutdownOutcome::Complete,
                _ = progress => CacheShutdownOutcome::Complete,
            }
        }
    }

    pub(crate) async fn wait_for_process_manager_shutdown<F>(
        process_manager: ProcessManager,
        force_shutdown_timeout: Option<Duration>,
        signals: Option<tokio::sync::watch::Receiver<u64>>,
        graceful_shutdown: F,
    ) where
        F: Future<Output = ()> + Send,
    {
        let is_interactive = force_shutdown_timeout.is_none();
        let mut shutdown_status = tokio::time::interval_at(
            tokio::time::Instant::now() + SLOW_SHUTDOWN_STATUS_INTERVAL,
            SLOW_SHUTDOWN_STATUS_INTERVAL,
        );
        shutdown_status.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let force_shutdown = Self::wait_for_forced_shutdown(force_shutdown_timeout, signals);
        pin!(graceful_shutdown, force_shutdown);

        loop {
            select! {
                _ = &mut graceful_shutdown => break,
                _ = shutdown_status.tick() => {
                    let tasks = process_manager.running_task_ids();
                    Self::emit_shutdown_status(&tasks);
                }
                reason = &mut force_shutdown => {
                    let tasks = process_manager.running_task_ids();
                    Self::emit_force_shutdown_message(reason, is_interactive, &tasks);
                    process_manager.kill_all().await;
                    break;
                }
            }
        }
    }
}

impl Run {
    pub(crate) fn setup_shutdown_handler(&self, proxy: Option<ProxyInterrupt>) {
        let signal_handler = self.services.signal_handler.clone();
        let Some(subscriber) = signal_handler.subscribe() else {
            if proxy.is_some() {
                warn!("Could not subscribe to signal handler for proxy shutdown");
            }
            return;
        };

        let skip_cache_writes = self.plan.opts.cache_opts.cache.skip_writes();
        let run_cache = self.session.run_cache().clone();
        let process_manager = self.services.processes.clone();
        let force_shutdown_timeout = Self::force_shutdown_timeout();
        let shutdown_started_emitted = self.services.shutdown_started_emitted.clone();
        let color_config = self.color_config();
        let use_tui = self.plan.opts.run_opts.output.presenter.use_tui();
        let process_signals = signal_handler.subscribe_signals();
        let cache_signals = signal_handler.subscribe_signals();
        if proxy.is_some() {
            info!("Proxy signal handler registered and waiting");
        }

        tokio::spawn(async move {
            let Ok(guard) = subscriber.listen().await else {
                debug!("signal handler exited before shutdown subscriber was notified");
                return;
            };
            let signal = guard.signal();
            if signal.is_some() {
                Self::emit_shutdown_started_once(
                    shutdown_started_emitted.as_ref(),
                    force_shutdown_timeout,
                );
            }

            let proxy_shutdown = async move {
                let Some(proxy) = proxy else {
                    return;
                };
                if signal.is_none() {
                    let _ = proxy.shutdown_handle.send(());
                    let _ = tokio::time::timeout(
                        Duration::from_millis(1000),
                        proxy.shutdown_complete_rx,
                    )
                    .await;
                    return;
                }

                info!("Signal received! Shutting down proxy BEFORE process manager stops");
                let _ = proxy.shutdown_handle.send(());
                debug!("Proxy shutdown signal sent, waiting for shutdown completion notification");

                match tokio::time::timeout(Duration::from_millis(1000), proxy.shutdown_complete_rx)
                    .await
                {
                    Ok(Ok(())) => {
                        info!("Proxy websocket close complete, now stopping child processes");
                    }
                    Ok(Err(_)) => {
                        warn!("Proxy shutdown notification channel closed unexpectedly");
                    }
                    Err(_) => {
                        info!("Proxy shutdown notification timed out after 1000 milliseconds");
                    }
                }
            };

            let process_shutdown = async move {
                if signal.is_none() {
                    process_manager.stop().await;
                    debug!("Child processes stopped");
                    return;
                }

                debug!("Signal received, stopping child processes");
                let graceful_process_manager = process_manager.clone();
                let graceful_shutdown = async move {
                    graceful_process_manager.shutdown(None).await;
                };
                Self::wait_for_process_manager_shutdown(
                    process_manager.clone(),
                    force_shutdown_timeout,
                    Some(process_signals),
                    graceful_shutdown,
                )
                .await;

                debug!("Child processes stopped");
            };

            let cache_shutdown = async move {
                if skip_cache_writes {
                    return;
                }

                let shutdown_reason = signal.map(|_| ShutdownReason::Signal);
                let spinner = (!use_tui).then(|| {
                    turborepo_style::start_spinner(
                        &color_config,
                        "...Finishing writing to cache...",
                    )
                });
                if use_tui {
                    turborepo_log::info(
                        turborepo_log::Source::turbo(turborepo_log::Subsystem::Cache),
                        "Finishing writing to cache...",
                    )
                    .emit();
                }

                if let Ok((status, closed)) = run_cache.shutdown_cache().await {
                    let fut = async {
                        loop {
                            tokio::time::sleep(std::time::Duration::from_secs(1)).await;

                            let (bytes_per_second, bytes_uploaded, bytes_total) = {
                                let status = status
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                let total_bps: f64 =
                                    status.values().filter_map(|task| task.average_bps()).sum();
                                let bytes_uploaded: usize =
                                    status.values().filter_map(|task| task.bytes()).sum();
                                let bytes_total: usize = status
                                    .iter()
                                    .filter(|(_hash, task)| !task.done())
                                    .filter_map(|(_hash, task)| task.size())
                                    .sum();
                                (total_bps, bytes_uploaded, bytes_total)
                            };

                            if bytes_total == 0 {
                                continue;
                            }

                            let mut formatter = human_format::Formatter::new();
                            let formatter = formatter.with_decimals(2).with_separator("");
                            let bytes_per_second =
                                formatter.with_units("B/s").format(bytes_per_second);
                            let bytes_remaining = formatter
                                .with_units("B")
                                .format(bytes_total.saturating_sub(bytes_uploaded) as f64);

                            if let Some(spinner) = spinner.as_ref() {
                                spinner.set_message(format!(
                                    "...Finishing writing to cache... ({bytes_remaining} \
                                     remaining, {bytes_per_second})"
                                ));
                            }
                        }
                    };

                    if Self::wait_for_cache_shutdown(
                        shutdown_reason,
                        force_shutdown_timeout,
                        Some(cache_signals),
                        async {
                            let _ = closed.await;
                        },
                        fut,
                    )
                    .await
                        == CacheShutdownOutcome::ForcedShutdown
                    {
                        tracing::debug!("received force shutdown while flushing cache, exiting");
                    }
                } else {
                    tracing::warn!("could not start shutdown, exiting");
                }
                if let Some(spinner) = spinner {
                    spinner.finish_and_clear();
                }
            };

            run_shutdown_plan(proxy_shutdown, process_shutdown, cache_shutdown).await;
        });
    }
}

/// Runs a run's shutdown steps in order: proxy, task processes, then cache.
async fn run_shutdown_plan<Proxy, Processes, Cache>(
    proxy: Proxy,
    processes: Processes,
    cache: Cache,
) where
    Proxy: Future<Output = ()>,
    Processes: Future<Output = ()>,
    Cache: Future<Output = ()>,
{
    proxy.await;
    processes.await;
    cache.await;
}

#[derive(Clone)]
pub struct RunStopper {
    manager: ProcessManager,
    run_cache: Arc<RunCache>,
    skip_cache_writes: bool,
}

impl RunStopper {
    pub async fn stop(&self) {
        self.manager.stop().await;
    }

    pub async fn shutdown(
        &self,
        force_shutdown_timeout: Option<Duration>,
        signals: Option<tokio::sync::watch::Receiver<u64>>,
    ) {
        let process_manager = self.manager.clone();
        let graceful_process_manager = process_manager.clone();
        let graceful_shutdown = async move {
            graceful_process_manager.shutdown(None).await;
        };
        Run::wait_for_process_manager_shutdown(
            process_manager,
            force_shutdown_timeout,
            signals,
            graceful_shutdown,
        )
        .await;
    }

    pub async fn shutdown_cache(
        &self,
        shutdown_reason: Option<ShutdownReason>,
        force_shutdown_timeout: Option<Duration>,
        signals: Option<tokio::sync::watch::Receiver<u64>>,
    ) {
        if self.skip_cache_writes {
            return;
        }

        let shutdown = async {
            if let Ok((_status, closed)) = self.run_cache.shutdown_cache().await {
                let _ = closed.await;
            }
        };
        Run::wait_for_cache_shutdown(
            shutdown_reason,
            force_shutdown_timeout,
            signals,
            shutdown,
            std::future::pending(),
        )
        .await;
    }

    pub fn cache_writes_enabled(&self) -> bool {
        !self.skip_cache_writes
    }

    pub async fn stop_tasks(&self, task_ids: &[turborepo_task_id::TaskId<'static>]) {
        self.manager.stop_tasks(task_ids).await;
    }
}

#[cfg(test)]
mod tests {
    use std::{future::pending, time::Duration};

    use turborepo_signals::ShutdownReason;

    use super::{CacheShutdownOutcome, ForceShutdownReason, Run, run_shutdown_plan};

    #[tokio::test]
    async fn cache_shutdown_close_does_not_arm_force_timeout() {
        let result = tokio::time::timeout(
            Duration::from_millis(30),
            Run::wait_for_cache_shutdown(
                Some(ShutdownReason::Close),
                Some(Duration::from_millis(10)),
                None,
                pending::<()>(),
                pending::<()>(),
            ),
        )
        .await;

        assert!(
            result.is_err(),
            "close-driven cache shutdown should not be cut off by the force timeout"
        );
    }

    #[tokio::test]
    async fn cache_shutdown_signal_uses_force_timeout() {
        let result = Run::wait_for_cache_shutdown(
            Some(ShutdownReason::Signal),
            Some(Duration::from_millis(10)),
            None,
            pending::<()>(),
            pending::<()>(),
        )
        .await;

        assert_eq!(result, CacheShutdownOutcome::ForcedShutdown);
    }

    #[tokio::test]
    async fn forced_shutdown_accepts_retained_second_signal_before_timeout() {
        let (tx, rx) = tokio::sync::watch::channel(1);
        tx.send(2).unwrap();

        let result = Run::wait_for_forced_shutdown(Some(Duration::from_secs(60)), Some(rx)).await;

        assert_eq!(result, ForceShutdownReason::Signal);
    }

    #[tokio::test]
    async fn cache_shutdown_accepts_retained_second_signal() {
        let (tx, rx) = tokio::sync::watch::channel(1);
        tx.send(2).unwrap();

        let result = Run::wait_for_cache_shutdown(
            Some(ShutdownReason::Signal),
            Some(Duration::from_secs(60)),
            Some(rx),
            pending::<()>(),
            pending::<()>(),
        )
        .await;

        assert_eq!(result, CacheShutdownOutcome::ForcedShutdown);
    }

    #[tokio::test]
    async fn shutdown_plan_runs_proxy_then_processes_then_cache() {
        use std::sync::{Arc, Mutex};

        let order = Arc::new(Mutex::new(Vec::new()));
        let proxy_order = order.clone();
        let process_order = order.clone();
        let cache_order = order.clone();

        run_shutdown_plan(
            async move {
                proxy_order.lock().unwrap().push("proxy start");
                tokio::task::yield_now().await;
                proxy_order.lock().unwrap().push("proxy done");
            },
            async move { process_order.lock().unwrap().push("processes") },
            async move { cache_order.lock().unwrap().push("cache") },
        )
        .await;

        assert_eq!(
            *order.lock().unwrap(),
            ["proxy start", "proxy done", "processes", "cache"]
        );
    }
}
