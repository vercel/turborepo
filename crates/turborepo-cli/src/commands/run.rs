use std::{future::Future, sync::Arc};

use tracing::Instrument;
use turborepo_api_client::SharedHttpClient;
use turborepo_log::StructuredLogSink;
use turborepo_query_api::QueryServer;
use turborepo_run::{self as run, LogSinks, builder::RunBuilder};
use turborepo_signals::{SignalHandler, listeners::get_signal};
use turborepo_telemetry::events::command::CommandEventBuilder;
use turborepo_tracing::TurboSubscriber;
use turborepo_types::{OutputPlan, StructuredOutput};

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
pub async fn run(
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

    let output = base.opts.run_opts.output.clone();
    let mut sinks = LogSinks::with_stdout_reserved(base.color_config, output.stdout_reserved);

    // Set up structured logging before initializing the global logger so
    // turbo messages during build() are also captured.
    let structured_sink = create_structured_sink(&output.structured);
    if let Some(ref sink) = structured_sink {
        sinks.with_structured_sink(sink.clone());
    }

    // When the structured sink writes the NDJSON stream, it takes the
    // terminal's place: omitting TerminalSink and TuiSink from the logger sends
    // ALL messages (including the shim warning below) exclusively through the
    // StructuredLogSink.
    if output.structured.terminal {
        sinks.without_terminal();
    }

    sinks.init_logger();

    if let Some(message) = global_warning {
        turborepo_log::warn(
            turborepo_log::Source::turbo(turborepo_log::Subsystem::Shim),
            message,
        )
        .emit();
    }

    // When verbosity is active, redirect tracing to a file before build()
    // so SCM, hashing, and config tracing is captured. Only done here
    // (not in the shim) because non-TUI commands should keep stderr output.
    let repo_root = base.repo_root.clone();
    if let Some(path) = subscriber.stderr_redirect_path() {
        // Already redirected (shouldn't happen, but be safe)
        tracing::debug!("stderr already redirected to {path}");
    } else if verbosity > 0
        && let Ok(path) = subscriber.redirect_stderr_to_file(repo_root.as_std_path())
    {
        tracing::debug!("Verbose tracing redirected to {path}");
    }

    let mut run_builder = {
        let _span = tracing::info_span!("run_builder_new").entered();
        let mut input = base.run_builder_input();
        input.managed_environment = managed;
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
        write_graph_plan(run_builder, telemetry, &mut sinks, &output, subscriber).await
    } else {
        execute_run(run_builder, &handler, telemetry, sinks, output, subscriber).await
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
    sinks: &mut LogSinks,
    output: &OutputPlan,
    subscriber: &TurboSubscriber,
) -> Result<i32, run::Error> {
    sinks.enable_for_stream();
    let plan = Box::pin(run_builder.plan(telemetry)).await?;
    if !output.structured.terminal && subscriber.stderr_redirect_path().is_some() {
        subscriber.restore_stderr();
    }
    plan.write_graph()?;
    Ok(0)
}

async fn execute_run(
    run_builder: RunBuilder,
    handler: &SignalHandler,
    telemetry: CommandEventBuilder,
    mut sinks: LogSinks,
    output: OutputPlan,
    subscriber: &TurboSubscriber,
) -> Result<i32, run::Error> {
    // Keep the run state out of the signal race and its callers. In debug
    // builds, moving it through those futures can exhaust the macOS main stack.
    let run_fut = Box::pin(run_with_ui(
        run_builder,
        handler,
        telemetry,
        &mut sinks,
        &output,
        subscriber,
    ));

    match wait_for_run_cleanup_on_signal(handler, run_fut).await {
        RunOutcome::Completed(result) | RunOutcome::Interrupted(result) => result,
    }
}

async fn run_with_ui(
    run_builder: RunBuilder,
    handler: &SignalHandler,
    telemetry: CommandEventBuilder,
    sinks: &mut LogSinks,
    output: &OutputPlan,
    subscriber: &TurboSubscriber,
) -> Result<i32, run::Error> {
    let (run, analytics_handle) = {
        let (run, analytics_handle) = run_builder.build(handler, telemetry).await?;
        (Arc::new(run), analytics_handle)
    };

    // Emit the prelude before TUI startup so it lands in the main terminal
    // buffer (survives TUI alternate-screen). TuiSink buffers these events and
    // flushes on connect().
    run.emit_run_prelude_logs();

    let (sender, handle) = {
        let _span = tracing::info_span!("start_ui").entered();
        // When the TUI starts, its thread holds the screen guard on the
        // terminal sink, silencing streamed output until the user toggles out
        // of the alternate screen or the render thread exits.
        run.start_ui(sinks.terminal.clone()).await?.unzip()
    };

    if let Some(ref tui_sender) = sender {
        sinks.tui.connect(tui_sender.clone());
        if let Some(path) = subscriber.stderr_redirect_path() {
            turborepo_log::info(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Tracing),
                format!("Verbose logs redirected to {path}"),
            )
            .emit();
        } else {
            subscriber.suppress_stderr();
        }
    } else {
        sinks.enable_for_stream();
        if !output.structured.terminal && subscriber.stderr_redirect_path().is_some() {
            subscriber.restore_stderr();
        }
    }

    let result = run.run(sender.clone(), false).await;

    if let Some(analytics_handle) = analytics_handle {
        analytics_handle.close_with_timeout().await;
    }

    if let Some(sender) = sender {
        sender.stop().await;
    }

    // Wait for TUI cleanup (terminal restoration, task persistence) before
    // printing anything else; render errors are logged by the watchdog inside
    // `start_ui`.
    if let Some(handle) = handle {
        handle.await.ok();
    }

    if let Some(path) = subscriber.stderr_redirect_path() {
        subscriber.restore_stderr();
        // The note is for the person watching, so it takes the same stream as
        // Turbo's own info lines: stderr while stdout carries machine data.
        if output.stdout_reserved {
            turborepo_stdio::stderrln!("Verbose logs written to {path}");
        } else {
            turborepo_stdio::stdoutln!("Verbose logs written to {path}");
        }
    }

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

fn create_structured_sink(output: &StructuredOutput) -> Option<Arc<StructuredLogSink>> {
    if !output.is_enabled() {
        return None;
    }

    let mut builder = StructuredLogSink::builder();

    if let Some(path) = &output.file {
        builder = builder.file_path(path.as_std_path());
        // Warn that structured logs capture ALL output including potential secrets.
        // This fires before the logger is initialized so we write to stderr directly.
        turborepo_stdio::stderrln!(
            "turbo: structured logs will capture all output (including potential secrets) to {}",
            path
        );
    }

    if output.terminal {
        builder = builder.terminal(true);
    }

    match builder.build() {
        Ok(sink) => Some(Arc::new(sink)),
        Err(e) => {
            // Structured logging is best-effort. This fires before the
            // global logger is initialized, so write to stderr directly.
            turborepo_stdio::stderrln!("turbo: failed to set up structured logging: {e}");
            None
        }
    }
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
