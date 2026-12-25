//! The human-facing front end of a run: its logger, prelude, and terminal UI.

use std::sync::Arc;

use tokio::task::JoinHandle;
use turborepo_log::StructuredLogSink;
use turborepo_tracing::{SwitchableWriterHandle, TurboSubscriber};
use turborepo_tui::TuiSender;
use turborepo_types::{OutputPlan, StructuredOutput};

use crate::{Error, LogSinks, Run, RunBuilderInput};

/// Sets up the run's output sinks and drives the prelude and terminal UI.
///
/// `turbo run` and `turbo watch` share this lifecycle so the logger,
/// structured output policy, and terminal UI start and stop in one order.
pub struct RunFrontend {
    output: OutputPlan,
    sinks: LogSinks,
    stderr: SwitchableWriterHandle,
    ui_sender: Option<TuiSender>,
    ui_handle: Option<JoinHandle<()>>,
}

impl RunFrontend {
    /// Install the global logger, emit the startup warning, and redirect
    /// verbose tracing before a run is built.
    pub fn new(
        input: &RunBuilderInput,
        subscriber: &TurboSubscriber,
        verbosity: u8,
        global_warning: Option<String>,
    ) -> Self {
        let output = input.opts.run_opts.output.clone();
        let mut sinks = LogSinks::with_stdout_reserved(input.color_config, output.stdout_reserved);

        // Set up structured logging before initializing the global logger so
        // turbo messages during build() are also captured.
        let structured_sink = create_structured_sink(&output.structured);
        if let Some(ref sink) = structured_sink {
            sinks.with_structured_sink(sink.clone());
        }

        // When the structured sink writes the NDJSON stream, it takes the
        // terminal's place: omitting TerminalSink and TuiSink from the logger
        // sends ALL messages (including the shim warning below) exclusively
        // through the StructuredLogSink.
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
        // so SCM, hashing, and config tracing is captured.
        if let Some(path) = subscriber.stderr_redirect_path() {
            tracing::debug!("stderr already redirected to {path}");
        } else if verbosity > 0
            && let Ok(path) = subscriber.redirect_stderr_to_file(input.repo_root.as_std_path())
        {
            tracing::debug!("Verbose tracing redirected to {path}");
        }

        Self {
            output,
            sinks,
            stderr: subscriber.stderr_handle(),
            ui_sender: None,
            ui_handle: None,
        }
    }

    /// Stop buffering for the stream sink when a plan-only command never
    /// starts the terminal UI.
    pub fn enable_for_stream(&self) {
        self.sinks.enable_for_stream();
    }

    /// Restore redirected tracing output after a plan-only command writes its
    /// machine-readable output.
    pub fn restore_stream_stderr(&self) {
        if !self.output.structured.terminal && self.stderr.redirect_path().is_some() {
            self.stderr.restore();
        }
    }

    /// Emit the run prelude, start the terminal UI, and connect the sinks.
    pub async fn start(&mut self, run: &Arc<Run>) -> Result<(), Error> {
        run.emit_run_prelude_logs();

        let (sender, handle) = {
            let _span = tracing::info_span!("start_ui").entered();
            // When the TUI starts, its thread holds the screen guard on the
            // terminal sink, silencing streamed output until the user toggles
            // out of the alternate screen or the render thread exits.
            run.start_ui(self.sinks.terminal.clone()).await?.unzip()
        };

        if let Some(ref tui_sender) = sender {
            self.sinks.tui.connect(tui_sender.clone());
            if let Some(path) = self.stderr.redirect_path() {
                turborepo_log::info(
                    turborepo_log::Source::turbo(turborepo_log::Subsystem::Tracing),
                    format!("Verbose logs redirected to {path}"),
                )
                .emit();
            } else {
                self.stderr.suppress();
            }
        } else {
            self.sinks.enable_for_stream();
            self.restore_stream_stderr();
        }

        self.ui_sender = sender;
        self.ui_handle = handle;
        Ok(())
    }

    /// A handle to the active terminal UI, if one started.
    pub fn ui_sender(&self) -> Option<TuiSender> {
        self.ui_sender.clone()
    }

    /// Stop the terminal UI and restore any redirected verbose tracing.
    pub async fn finish(&mut self) {
        if let Some(sender) = self.ui_sender.take() {
            sender.stop().await;
        }

        // Wait for TUI cleanup (terminal restoration, task persistence) before
        // printing anything else; render errors are logged by the watchdog
        // inside `start_ui`.
        if let Some(handle) = self.ui_handle.take() {
            handle.await.ok();
        }

        if let Some(path) = self.stderr.redirect_path() {
            self.stderr.restore();
            // The note is for the person watching, so it takes the same stream
            // as Turbo's own info lines: stderr while stdout carries machine
            // data.
            if self.output.stdout_reserved {
                turborepo_stdio::stderrln!("Verbose logs written to {path}");
            } else {
                turborepo_stdio::stdoutln!("Verbose logs written to {path}");
            }
        }
    }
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
