use std::{future::Future, sync::Arc};

use tracing::Instrument;
use turborepo_api_client::SharedHttpClient;
use turborepo_query_api::QueryServer;
use turborepo_run::{self as run, RunFrontend, builder::RunBuilder};
use turborepo_signals::{SignalHandler, listeners::get_signal};
use turborepo_telemetry::events::command::CommandEventBuilder;
use turborepo_tracing::TurboSubscriber;

use crate::commands::{RunCtx, managed};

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
