use std::{future::Future, sync::Arc};

use tracing::{Instrument, error, warn};
use turborepo_api_client::SharedHttpClient;
use turborepo_query_api::QueryServer;
use turborepo_run::{self as run, RunFrontend, builder::RunBuilder};
use turborepo_shim::Handoff;
use turborepo_signals::{ShutdownReason, SignalHandler, listeners::get_signal};
use turborepo_telemetry::events::command::CommandEventBuilder;
use turborepo_tracing::{TurboSubscriber, inject_trace_metadata};

use crate::{
    cli::{Args, CliCommand, ExecutionArgs, RunArgs, error, picker},
    commands::{RunCtx, managed},
};

#[derive(Debug, PartialEq, Eq)]
enum RunOutcome<T> {
    Completed(T),
    Interrupted(T),
}

async fn wait_for_run_cleanup_on_signal<F, T>(handler: &SignalHandler, run_fut: F) -> RunOutcome<T>
where
    F: Future<Output = T>,
{
    tokio::pin!(run_fut);

    tokio::select! {
        biased;
        _ = handler.signal_started() => {
            // Keep the run future alive so the TUI can continue rendering task
            // output until shutdown drains and the UI closes cleanly.
            let result = (&mut run_fut).await;
            handler
                .done()
                .instrument(tracing::info_span!("signal_handler_done"))
                .await;
            RunOutcome::Interrupted(result)
        }
        result = &mut run_fut => {
            handler
                .close()
                .instrument(tracing::info_span!("signal_handler_close"))
                .await;
            RunOutcome::Completed(result)
        }
    }
}

/// Runs the requested tasks across packages.
pub(crate) struct Run<'a> {
    pub run_args: RunArgs,
    pub execution_args: ExecutionArgs,
    pub args: &'a Args,
    pub http_client: SharedHttpClient,
    pub query_server: Option<Arc<dyn QueryServer>>,
    pub logger: &'a TurboSubscriber,
    pub handoff: &'a Handoff,
}

impl CliCommand for Run<'_> {
    type Context = RunCtx;
    const NAME: &'static str = "run";

    async fn run(
        self,
        mut base: RunCtx,
        event: CommandEventBuilder,
    ) -> Result<i32, crate::cli::Error> {
        event.track_ui_mode(base.ui_mode());

        if self.execution_args.tasks.is_empty() {
            if !picker::interactive(&base.env) {
                let tasks = error::potential_tasks(&base, event.clone()).await?;
                error::print_potential_tasks(tasks, base.color_config);
                finalize_chrome_profile(self.logger, base.version());
                return Ok(1);
            }
            let signal = get_signal()?;
            let handler = SignalHandler::new(signal);
            let discovered = error::discover_picker_tasks(&base, event.clone()).await;
            let discovered = match discovered {
                Ok(discovered) => discovered,
                Err(err) => {
                    handler.close().await;
                    return Err(err);
                }
            };
            if handler.shutdown_reason() == Some(ShutdownReason::Signal) {
                handler.done().await;
                finalize_chrome_profile(self.logger, base.version());
                return Ok(0);
            }
            if discovered.tasks.is_empty() {
                handler.close().await;
                error::print_potential_tasks(discovered.potential_tasks, base.color_config);
                finalize_chrome_profile(self.logger, base.version());
                return Ok(1);
            }
            let mut picker_opts = base.opts.clone();
            picker_opts.run_opts.single_package = discovered.single_package;
            let picked = picker::pick(
                discovered.tasks,
                discovered.root_tasks,
                picker_opts,
                base.color_config,
                &handler,
            )
            .await
            .map_err(crate::cli::Error::Picker);
            handler.close().await;
            if handler.shutdown_reason() == Some(ShutdownReason::Signal) {
                finalize_chrome_profile(self.logger, base.version());
                return Ok(0);
            }
            let Some(selected) = picked? else {
                finalize_chrome_profile(self.logger, base.version());
                return Ok(0);
            };
            base.opts.run_opts.tasks = selected;
        }

        self.run_args.track(&event);
        self.args.track_run_config_flags(&event);
        self.args.track_execution_config_flags(&event);
        let verbosity: u8 = self.args.verbosity.into();
        let version = base.version();
        let exit_code = run(
            base,
            event,
            self.http_client,
            self.query_server.clone(),
            self.logger,
            verbosity,
            self.handoff.global_warning().map(str::to_owned),
        )
        .await
        .inspect(|code| {
            if *code != 0 {
                error!("run failed: command  exited ({code})");
            }
        })?;

        // Chrome tracing is enabled early in shim::run(). Here we just
        // flush and generate the markdown summary.
        finalize_chrome_profile(self.logger, version);

        Ok(exit_code)
    }
}

fn finalize_chrome_profile(logger: &TurboSubscriber, version: &str) {
    let Some(file_path) = logger.chrome_tracing_file() else {
        return;
    };

    let _ = logger.flush_chrome_tracing();

    if let Err(e) = inject_trace_metadata(std::path::Path::new(&file_path), version) {
        warn!("Failed to inject trace metadata: {e}");
    }

    let md_path = format!("{file_path}.md");
    if let Err(e) = turborepo_profile_md::trace_to_markdown(
        std::path::Path::new(&file_path),
        std::path::Path::new(&md_path),
    ) {
        warn!("Failed to generate profile markdown: {e}");
    }
}

#[tracing::instrument(skip_all)]
pub(crate) async fn run(
    base: RunCtx,
    telemetry: CommandEventBuilder,
    http_client: SharedHttpClient,
    query_server: Option<Arc<dyn QueryServer>>,
    subscriber: &TurboSubscriber,
    verbosity: u8,
    global_warning: Option<String>,
) -> Result<i32, run::Error> {
    let managed = managed::select(&base)?;
    let signal = get_signal()?;
    let handler = SignalHandler::new(signal);

    let mut input = base.run_builder_input();
    input.managed_environment = managed;
    let frontend = RunFrontend::new(&input, subscriber, verbosity, global_warning);

    let mut run_builder = {
        let _span = tracing::info_span!("run_builder_new").entered();
        RunBuilder::new(input, Some(http_client))?
    };
    if let Some(qs) = query_server {
        run_builder = run_builder.with_query_server(qs);
    }
    // The inferred test tasks run the tests the change can affect.
    run_builder = run_builder.with_affected_tests(std::sync::Arc::new(
        crate::commands::affected_tests::CargoAffectedTests,
    ));

    // `--graph` prints the task graph and stops at the plan, before any run
    // session, cache, network client, or UI opens.
    let result = if run_builder.graph_requested() {
        write_graph_plan(run_builder, telemetry, &frontend).await
    } else {
        Box::pin(execute_run(run_builder, &handler, telemetry, frontend)).await
    };

    {
        let _span = tracing::info_span!("log_flush").entered();
        turborepo_log::flush();
    }
    result
}

async fn write_graph_plan(
    run_builder: RunBuilder,
    telemetry: CommandEventBuilder,
    frontend: &RunFrontend,
) -> Result<i32, run::Error> {
    frontend.enable_for_stream();
    let plan = Box::pin(run_builder.plan(telemetry)).await?;
    frontend.restore_stream_stderr();
    plan.write_graph()?;
    Ok(0)
}

async fn execute_run(
    run_builder: RunBuilder,
    handler: &SignalHandler,
    telemetry: CommandEventBuilder,
    frontend: RunFrontend,
) -> Result<i32, run::Error> {
    // Keep the run state out of the signal race and its callers. In debug
    // builds, moving it through those futures can exhaust the macOS main stack.
    let run_fut = Box::pin(run_with_ui(run_builder, handler, telemetry, frontend));

    match wait_for_run_cleanup_on_signal(handler, run_fut).await {
        RunOutcome::Completed(result) | RunOutcome::Interrupted(result) => result,
    }
}

async fn run_with_ui(
    run_builder: RunBuilder,
    handler: &SignalHandler,
    telemetry: CommandEventBuilder,
    mut frontend: RunFrontend,
) -> Result<i32, run::Error> {
    let (run, analytics_handle) = {
        let (run, analytics_handle) = run_builder.build(handler, telemetry).await?;
        (Arc::new(run), analytics_handle)
    };

    frontend.start(&run).await?;

    let result = run.run(frontend.ui_sender(), false).await;

    if let Some(analytics_handle) = analytics_handle {
        analytics_handle.close_with_timeout().await;
    }

    frontend.finish().await;

    // `turbo run` ends the process right after this returns (see
    // `process_exit::exit`, which already skips stack-local destructors).
    // Dropping the run here would walk the package graph, lockfile, engine,
    // and repo index only to free memory the OS reclaims at exit. Nothing in
    // `Run` relies on `Drop` for cleanup: child processes, the cache,
    // analytics, and the UI are shut down explicitly above or by the signal
    // handler.
    std::mem::forget(run);

    result
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::stream;
    use tokio::sync::oneshot;
    use turborepo_signals::{SignalHandler, signals::Signal};

    use super::{RunOutcome, wait_for_run_cleanup_on_signal};

    const DEFAULT_SIGNAL: Signal = Signal::Interrupt;

    #[tokio::test]
    async fn signal_wait_keeps_run_future_alive_until_cleanup_finishes() {
        let (signal_tx, signal_rx) = oneshot::channel();
        let handler = SignalHandler::new(stream::once(async move {
            signal_rx.await.ok();
            Some(DEFAULT_SIGNAL)
        }));

        let (cleanup_started_tx, cleanup_started_rx) = oneshot::channel();
        let (cleanup_finish_tx, cleanup_finish_rx) = oneshot::channel();

        let outcome = tokio::spawn({
            let handler = handler.clone();
            async move {
                wait_for_run_cleanup_on_signal(&handler, async move {
                    cleanup_started_tx.send(()).ok();
                    cleanup_finish_rx.await.ok();
                    "cleaned-up"
                })
                .await
            }
        });

        signal_tx.send(DEFAULT_SIGNAL).unwrap();
        cleanup_started_rx.await.unwrap();

        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(
            !outcome.is_finished(),
            "signal handling should keep the run future alive until cleanup completes"
        );

        cleanup_finish_tx.send(()).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(1), outcome)
            .await
            .expect("cleanup should finish promptly")
            .unwrap();

        assert_eq!(outcome, RunOutcome::Interrupted("cleaned-up"));
    }
}
