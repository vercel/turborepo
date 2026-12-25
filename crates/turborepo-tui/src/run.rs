use std::{
    io::{self, Write},
    sync::Arc,
    time::Duration,
};

use ratatui::{Terminal, backend::CrosstermBackend};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};
use tracing::debug;
use turbopath::AbsoluteSystemPathBuf;
use turborepo_stdio::Stdout;
use turborepo_style::{ColorConfig, GREY};
use turborepo_ui::{ScreenGuard, TerminalSink};

use super::{
    AppReceiver, Debouncer, Error, Event, InputOptions,
    app::App,
    event::{CacheResult, StreamScope},
    input,
    preferences::PreferenceLoader,
    update::update,
    view::view,
};

/// Maximum TUI render cadence. State changes still render on demand.
pub const FRAMERATE: Duration = Duration::from_millis(16);
const RESIZE_DEBOUNCE_DELAY: Duration = Duration::from_millis(10);

/// Logical display state of the render loop.
///
/// The user can switch between the interactive TUI (alternate screen) and
/// streamed plain logs (main screen) repeatedly within one invocation. The
/// allocated ratatui `Terminal` is kept alive across stream excursions; only
/// the alternate-screen escape sequences are toggled. Raw mode stays enabled
/// the whole time (decoupled from this state) so the toggle hotkey is always
/// catchable.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum DisplayState {
    /// Nothing rendered yet (before the first non-cached task starts).
    Inactive,
    /// TUI is active and owns the alternate screen.
    Tui,
    /// Streaming plain logs to the main screen via `TerminalSink`.
    Streaming,
}

/// Handle the rendering of the `App` widget based on events received by
/// `receiver`
pub async fn run_app(
    tasks: Vec<String>,
    receiver: AppReceiver,
    color_config: ColorConfig,
    repo_root: &AbsoluteSystemPathBuf,
    scrollback_len: u64,
    interrupt: Option<Arc<dyn Fn() + Send + Sync>>,
    mut screen: ScreenGuard,
) -> Result<(), Error> {
    // Get terminal size before potentially entering alternate screen
    let size = crossterm::terminal::size().map_err(|source| crate::Error::Io {
        operation: "run_app",
        source,
    })?;
    let preferences = PreferenceLoader::new(repo_root);

    let mut app: App<Box<dyn io::Write + Send>> =
        App::new(size.1, size.0, tasks, preferences, scrollback_len)?;
    let (crossterm_tx, crossterm_rx) = mpsc::channel(1024);
    input::start_crossterm_stream(crossterm_tx);

    // Terminal is lazily initialized - only started when a non-cached task runs.
    // Once allocated it is kept alive across TUI<->stream toggles.
    let mut terminal: Option<Terminal<CrosstermBackend<Stdout>>> = None;
    let mut display = DisplayState::Inactive;
    // Raw mode is enabled once on first activation and disabled once at the end.
    let mut raw_mode_enabled = false;

    let (result, callback) = match run_app_inner(
        &mut terminal,
        &mut display,
        &mut raw_mode_enabled,
        &mut app,
        receiver,
        crossterm_rx,
        color_config,
        interrupt.as_deref(),
        &mut screen,
    )
    .await
    {
        Ok(callback) => (Ok(()), callback),
        Err(err) => {
            debug!("tui shutting down: {err}");
            (Err(err), None)
        }
    };

    let cleanup_result = final_cleanup(
        terminal,
        display,
        raw_mode_enabled,
        app,
        callback,
        &mut screen,
    );

    // Safety net for racy shutdowns: if any restore step failed (or startup
    // failed partway), fall back to raw escape sequences so we never exit
    // leaving the user's terminal in the alternate screen or raw mode. This is
    // a flag-gated no-op when cleanup fully succeeded.
    super::panic_handler::restore_terminal_best_effort();

    cleanup_result.map_err(|source| crate::Error::Io {
        operation: "run_app",
        source,
    })?;
    result
}

/// Spawn the TUI on a dedicated thread.
///
/// Ghostty's terminal types are `!Send`, so the TUI must not run on the main
/// Tokio worker pool. This helper owns a single-threaded runtime on a dedicated
/// OS thread and returns a `JoinHandle` that can be awaited from any task.
pub fn spawn_run_app(
    tasks: Vec<String>,
    receiver: AppReceiver,
    color_config: ColorConfig,
    repo_root: AbsoluteSystemPathBuf,
    scrollback_len: u64,
    interrupt: Option<Arc<dyn Fn() + Send + Sync>>,
    terminal_sink: Arc<TerminalSink>,
) -> Result<tokio::task::JoinHandle<Result<(), Error>>, Error> {
    let screen = terminal_sink
        .try_acquire_screen()
        .ok_or(Error::ScreenAlreadyOwned)?;
    let (done_tx, done_rx) = oneshot::channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| crate::Error::Io {
            operation: "spawn_run_app",
            source,
        })?;

    std::thread::Builder::new()
        .name("turbo-tui".into())
        .spawn(move || {
            let result = runtime.block_on(run_app(
                tasks,
                receiver,
                color_config,
                &repo_root,
                scrollback_len,
                interrupt,
                screen,
            ));
            done_tx.send(result).ok();
        })
        .map_err(Error::ThreadSpawn)?;

    Ok(tokio::spawn(async move {
        done_rx.await.map_err(|_| Error::ThreadJoin)?
    }))
}

/// Check if an event indicates we need to start rendering the TUI.
/// We start rendering when we receive a cache miss (meaning a task will
/// actually run) or when tasks are updated (which only happens in watch mode,
/// where the TUI must always render so the user can see status and interact).
fn should_start_terminal(event: &Event) -> bool {
    matches!(
        event,
        Event::Status {
            result: CacheResult::Miss,
            ..
        } | Event::UpdateTasks { .. }
    )
}

// Break out inner loop so we can use `?` without worrying about cleaning up the
// terminal.
#[expect(clippy::too_many_arguments)]
async fn run_app_inner(
    terminal: &mut Option<Terminal<CrosstermBackend<Stdout>>>,
    display: &mut DisplayState,
    raw_mode_enabled: &mut bool,
    app: &mut App<Box<dyn io::Write + Send>>,
    mut receiver: AppReceiver,
    mut crossterm_rx: mpsc::Receiver<crossterm::event::Event>,
    color_config: ColorConfig,
    interrupt: Option<&(dyn Fn() + Send + Sync)>,
    screen: &mut ScreenGuard,
) -> Result<Option<oneshot::Sender<()>>, Error> {
    receiver.publish_pane_size(app.pane_size());

    let mut last_render = Instant::now();
    let mut resize_debouncer = Debouncer::new(RESIZE_DEBOUNCE_DELAY);
    let mut callback = None;
    let mut needs_rerender = true;

    while let Some(polled) = poll(
        app.input_options()?,
        &mut receiver,
        &mut crossterm_rx,
        next_deadline(
            app,
            &resize_debouncer,
            *display,
            needs_rerender,
            last_render,
        ),
    )
    .await
    {
        let now = Instant::now();
        if matches!(polled, PollResult::Deadline) {
            if app.tick_selection_autoscroll(now)? {
                needs_rerender = true;
            }
            if app.clear_expired_clipboard_notice() {
                needs_rerender = true;
            }
        }

        if let PollResult::Event(event) = polled {
            // Check if we need to start the terminal (on first cache miss). The
            // first activation always enters the TUI (the default mode).
            if *display == DisplayState::Inactive && should_start_terminal(&event) {
                if !*raw_mode_enabled {
                    enable_input(color_config, screen).map_err(|source| crate::Error::Io {
                        operation: "run_app_inner",
                        source,
                    })?;
                    *raw_mode_enabled = true;
                }
                enter_alt_screen(terminal).map_err(|source| crate::Error::Io {
                    operation: "run_app_inner",
                    source,
                })?;
                *display = DisplayState::Tui;
                // Render initial state to paint the screen
                if let Some(terminal) = terminal.as_mut() {
                    terminal
                        .draw(|f| view(app, f))
                        .map_err(|source| crate::Error::Io {
                            operation: "run_app_inner",
                            source,
                        })?;
                }
                last_render = Instant::now();
            }

            // Toggling between TUI and streamed logs has terminal/sink side effects
            // that must happen here (not in `update`, which only mutates `App`).
            if let Event::ToggleStream { scope } = &event {
                handle_toggle_stream(terminal, display, app, screen, scope, color_config)?;
                last_render = Instant::now();
                continue;
            }

            needs_rerender = true;
            let mut event = Some(event);
            let mut resize_event = None;
            if matches!(event, Some(Event::Resize { .. }))
                && let Some(event) = event.take()
            {
                resize_event = resize_debouncer.update(event);
            }
            if let Some(resize) = resize_event.take().or_else(|| resize_debouncer.query()) {
                // If we got a resize event, make sure to update ratatui backend even
                // while streaming, so the view is correct when we return to the TUI.
                if let Some(term) = terminal.as_mut() {
                    term.autoresize().map_err(|source| crate::Error::Io {
                        operation: "run_app_inner",
                        source,
                    })?;
                }
                update(app, resize, interrupt)?;
                receiver.publish_pane_size(app.pane_size());
            }
            if let Some(event) = event {
                callback = update(app, event, interrupt)?;
                receiver.publish_pane_size(app.pane_size());
                if callback.is_some() {
                    drain_after_stop(terminal, *display, app, &mut receiver, &mut last_render)
                        .await?;
                    break;
                }
                if app.done {
                    break;
                }
            }
        }

        if let Some(resize) = resize_debouncer.query() {
            if let Some(term) = terminal.as_mut() {
                term.autoresize().map_err(|source| crate::Error::Io {
                    operation: "run_app_inner",
                    source,
                })?;
            }
            update(app, resize, interrupt)?;
            receiver.publish_pane_size(app.pane_size());
            needs_rerender = true;
        }

        // Only render the TUI when it owns the screen. While streaming, the
        // `TerminalSink` produces output directly and we must not draw.
        if *display == DisplayState::Tui
            && let Some(term) = terminal.as_mut()
            && FRAMERATE <= last_render.elapsed()
            && needs_rerender
        {
            term.draw(|f| view(app, f))
                .map_err(|source| crate::Error::Io {
                    operation: "run_app_inner",
                    source,
                })?;
            last_render = Instant::now();
            needs_rerender = false;
        }
    }

    Ok(callback)
}

/// Switch between the TUI and streamed logs. The allocated `Terminal` is kept
/// alive; only the alternate screen and the screen guard state are toggled.
fn handle_toggle_stream(
    terminal: &mut Option<Terminal<CrosstermBackend<Stdout>>>,
    display: &mut DisplayState,
    app: &mut App<Box<dyn io::Write + Send>>,
    screen: &mut ScreenGuard,
    scope: &StreamScope,
    color_config: ColorConfig,
) -> Result<(), Error> {
    app.cancel_selection_drag();
    match *display {
        DisplayState::Tui => {
            let Some(term) = terminal.as_mut() else {
                return Ok(());
            };
            // Capture the selected task before leaving the TUI.
            let filter = match scope {
                StreamScope::All => None,
                StreamScope::SelectedTask => app.active_task().ok().map(|task| task.to_owned()),
            };
            leave_alt_screen(term).map_err(|source| crate::Error::Io {
                operation: "handle_toggle_stream",
                source,
            })?;
            screen.stream(filter.clone());
            print_stream_banner(color_config, filter.as_deref());
            // Backfill the history printed while the TUI owned the screen so
            // the user sees the full log, not just output from this moment on.
            app.replay_to_sink(screen.sink(), filter.as_deref());
            *display = DisplayState::Streaming;
        }
        DisplayState::Streaming => {
            // Stop streaming before re-entering the alternate screen so the two
            // writers never contend for stdout.
            screen.take_screen();
            enter_alt_screen(terminal).map_err(|source| crate::Error::Io {
                operation: "handle_toggle_stream",
                source,
            })?;
            if let Some(term) = terminal.as_mut() {
                term.draw(|f| view(app, f))
                    .map_err(|source| crate::Error::Io {
                        operation: "handle_toggle_stream",
                        source,
                    })?;
            }
            *display = DisplayState::Tui;
        }
        // Nothing is rendering yet; ignore until the first task runs.
        DisplayState::Inactive => {}
    }
    Ok(())
}

/// Print a light-grey line marking the boundary where streamed logs begin.
/// Always uses `\r\n` because raw mode is enabled whenever we stream.
fn print_stream_banner(color_config: ColorConfig, task: Option<&str>) {
    let label = match task {
        Some(task) => format!("Streaming logs for {task}. Press h to return to the TUI."),
        None => "Streaming logs for all tasks. Press s to return to the TUI.".to_string(),
    };
    let styled = color_config.apply(GREY.apply_to(label));
    let mut stdout = turborepo_stdio::stdout();
    let _ = write!(stdout, "\r\n{styled}\r\n");
    let _ = stdout.flush();
}

async fn drain_after_stop(
    terminal: &mut Option<Terminal<CrosstermBackend<Stdout>>>,
    display: DisplayState,
    app: &mut App<Box<dyn io::Write + Send>>,
    receiver: &mut AppReceiver,
    last_render: &mut Instant,
) -> Result<(), Error> {
    receiver.close();
    let mut needs_rerender = false;
    // Only draw if the TUI currently owns the screen; while streaming the
    // `TerminalSink` has already emitted everything.
    let drawing = display == DisplayState::Tui;

    while let Some(event) = receiver.recv().await {
        needs_rerender = true;
        update(app, event, None)?;

        if drawing
            && let Some(term) = terminal.as_mut()
            && FRAMERATE <= last_render.elapsed()
            && needs_rerender
        {
            term.draw(|f| view(app, f))
                .map_err(|source| crate::Error::Io {
                    operation: "drain_after_stop",
                    source,
                })?;
            *last_render = Instant::now();
            needs_rerender = false;
        }
    }

    if drawing
        && let Some(term) = terminal.as_mut()
        && needs_rerender
    {
        term.draw(|f| view(app, f))
            .map_err(|source| crate::Error::Io {
                operation: "drain_after_stop",
                source,
            })?;
        *last_render = Instant::now();
    }

    app.done = true;
    Ok(())
}

enum PollResult {
    Event(Event),
    Deadline,
}

fn next_deadline(
    app: &App<Box<dyn io::Write + Send>>,
    resize_debouncer: &Debouncer<Event>,
    display: DisplayState,
    needs_rerender: bool,
    last_render: Instant,
) -> Option<Instant> {
    [
        app.selection_autoscroll
            .as_ref()
            .map(|scroll| scroll.next_scroll_at),
        app.clipboard_notice_expiry,
        resize_debouncer.deadline().map(Instant::from_std),
        (display == DisplayState::Tui && needs_rerender).then_some(last_render + FRAMERATE),
    ]
    .into_iter()
    .flatten()
    .min()
}

/// Wait for an application event, terminal input, or the next locally-owned
/// deadline. Returns `None` only once the application event channel is closed.
async fn poll(
    input_options: InputOptions<'_>,
    receiver: &mut AppReceiver,
    crossterm_rx: &mut mpsc::Receiver<crossterm::event::Event>,
    deadline: Option<Instant>,
) -> Option<PollResult> {
    loop {
        let sleep_until = tokio::time::sleep_until(
            deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(86_400)),
        );
        tokio::pin!(sleep_until);

        tokio::select! {
            () = &mut sleep_until, if deadline.is_some() => return Some(PollResult::Deadline),
            event = receiver.recv() => return event.map(PollResult::Event),
            event = crossterm_rx.recv(), if !crossterm_rx.is_closed() => {
                if let Some(event) = event.and_then(|event| input_options.handle_crossterm_event(event)) {
                    return Some(PollResult::Event(event));
                }
            }
        }
    }
}

const MIN_HEIGHT: u16 = 10;
const MIN_WIDTH: u16 = 20;

pub fn terminal_big_enough() -> Result<bool, Error> {
    let (width, height) = crossterm::terminal::size().map_err(|source| crate::Error::Io {
        operation: "terminal_big_enough",
        source,
    })?;
    Ok(width >= MIN_WIDTH && height >= MIN_HEIGHT)
}

/// Enable raw mode and configure color output. Called once, lazily, the first
/// time the render loop takes ownership of terminal input. Raw mode then stays
/// on for the rest of the run (across TUI<->stream toggles) so the toggle
/// hotkey is always catchable.
#[tracing::instrument(skip(screen))]
fn enable_input(color_config: ColorConfig, screen: &mut ScreenGuard) -> io::Result<()> {
    if color_config.should_strip_ansi() {
        crossterm::style::force_color_output(false);
    }
    crossterm::terminal::enable_raw_mode()?;
    // Stream output must be `\r\n`-normalized while raw mode is on.
    screen.set_raw_terminal(true);
    super::panic_handler::set_raw_mode_enabled();
    Ok(())
}

/// Enter the alternate screen, building the ratatui `Terminal` on first use and
/// reusing it (forcing a full repaint) on subsequent re-entries. Does not touch
/// raw mode.
fn enter_alt_screen(terminal: &mut Option<Terminal<CrosstermBackend<Stdout>>>) -> io::Result<()> {
    let mut stdout = turborepo_stdio::stdout();
    // Ensure all pending writes are flushed before we switch to alternative screen
    stdout.flush()?;

    // Track terminal-state modification before issuing the commands: if the
    // execute partially applies (e.g. mouse capture enabled but the flush
    // fails), cleanup must still attempt restoration. Best-effort cleanup
    // tolerates disabling state that was never enabled.
    super::panic_handler::set_mouse_capture_enabled();
    super::panic_handler::set_tui_active();
    crossterm::execute!(
        stdout,
        crossterm::event::EnableMouseCapture,
        crossterm::terminal::EnterAlternateScreen
    )?;

    match terminal.as_mut() {
        // Re-entering after a stream excursion: force a full repaint.
        Some(term) => {
            clear_without_cursor_query(term)?;
            term.hide_cursor()?;
        }
        None => {
            let backend = CrosstermBackend::new(stdout);
            let mut term = Terminal::with_options(
                backend,
                ratatui::TerminalOptions {
                    viewport: ratatui::Viewport::Fullscreen,
                },
            )?;
            term.hide_cursor()?;
            *terminal = Some(term);
        }
    }

    Ok(())
}

/// Record `result` into `first_error`, keeping the earliest failure.
///
/// Terminal restoration must be best-effort: aborting a restore sequence
/// halfway (e.g. because the terminal went away during a racy shutdown) would
/// leave the user's terminal stuck in the alternate screen, raw mode, or with
/// mouse capture enabled. Each step is attempted regardless of earlier
/// failures and the first error is surfaced at the end.
fn record_restore_error(first_error: &mut Option<io::Error>, result: io::Result<()>) {
    if let Err(err) = result
        && first_error.is_none()
    {
        *first_error = Some(err);
    }
}

/// Clear the backend without querying the cursor position. Ratatui's
/// `Terminal::clear` queries the terminal in 0.30.2, which can race with our
/// input reader (and block in terminal emulators that don't answer). Swapping
/// buffers forces a full repaint when we re-enter the alternate screen.
fn clear_without_cursor_query(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> io::Result<()> {
    ratatui::backend::Backend::clear(terminal.backend_mut())?;
    terminal.swap_buffers();
    Ok(())
}

/// Leave the alternate screen, returning to the main screen with the cursor
/// visible and mouse capture off (so native terminal scrollback/selection
/// works while streaming). Does not touch raw mode.
///
/// Restoration is best-effort: every step runs even if an earlier one fails,
/// and the first error is returned. State-tracking flags are only cleared when
/// the corresponding step succeeds, so the panic handler or the caller's
/// fallback can re-attempt restoration.
fn leave_alt_screen(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> io::Result<()> {
    let mut first_error = None;

    record_restore_error(&mut first_error, clear_without_cursor_query(terminal));

    // On Windows, we must only call DisableMouseCapture if EnableMouseCapture
    // was called first, because crossterm requires the original console mode
    // to be saved before it can be restored. Calling DisableMouseCapture without
    // first calling EnableMouseCapture causes "Initial console modes not set"
    // error.
    //
    // On Unix, we can safely always disable mouse capture as it uses escape
    // sequences that are idempotent.
    //
    // Mouse capture and the alternate screen are restored in separate steps so
    // a failure in one cannot prevent the other.
    #[cfg(windows)]
    let disable_mouse_capture = super::panic_handler::is_mouse_capture_enabled();
    #[cfg(not(windows))]
    let disable_mouse_capture = true;

    if disable_mouse_capture {
        let result = crossterm::execute!(
            terminal.backend_mut(),
            crossterm::event::DisableMouseCapture
        );
        if result.is_ok() {
            super::panic_handler::set_mouse_capture_disabled();
        }
        record_restore_error(&mut first_error, result);
    }

    let leave_result = crossterm::execute!(
        terminal.backend_mut(),
        crossterm::terminal::LeaveAlternateScreen
    );
    if leave_result.is_ok() {
        // TUI no longer owns the screen; a panic now should not try to leave
        // the alternate screen.
        super::panic_handler::set_tui_inactive();
    }
    record_restore_error(&mut first_error, leave_result);

    record_restore_error(&mut first_error, terminal.show_cursor());
    record_restore_error(&mut first_error, terminal.backend_mut().flush());

    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Restores terminal to expected state at the end of the run, handling both the
/// case where we exit from the TUI (must leave the alternate screen) and from
/// streamed logs (already on the main screen).
///
/// Cleanup is best-effort: every step runs even if an earlier one fails, and
/// the first error is returned. State-tracking flags are only cleared when the
/// corresponding restore step succeeds, so `restore_terminal_best_effort` can
/// re-attempt whatever is still outstanding.
#[tracing::instrument(skip_all)]
fn final_cleanup(
    terminal: Option<Terminal<CrosstermBackend<Stdout>>>,
    display: DisplayState,
    raw_mode_enabled: bool,
    mut app: App<Box<dyn io::Write + Send>>,
    callback: Option<oneshot::Sender<()>>,
    screen: &mut ScreenGuard,
) -> io::Result<()> {
    let mut first_error = None;

    if let Some(mut terminal) = terminal
        && display == DisplayState::Tui
    {
        // Only leave the alternate screen if we're currently in it. When
        // streaming we're already on the main screen with the cursor shown.
        record_restore_error(&mut first_error, leave_alt_screen(&mut terminal));
    }

    // Keep the stream sink silent and clear any task filter while persisted
    // output and summary are written directly to stdout.
    screen.take_screen();

    record_restore_error(&mut first_error, app.persist_tasks());
    record_restore_error(&mut first_error, app.persist_summary());
    app.preferences.flush_to_disk().ok();

    if raw_mode_enabled {
        screen.set_raw_terminal(false);
        let raw_result = crossterm::terminal::disable_raw_mode();
        if raw_result.is_ok() {
            super::panic_handler::set_raw_mode_disabled();
        }
        record_restore_error(&mut first_error, raw_result);
    }

    // We can close the channel now that terminal restoration has been
    // attempted. Note that on failure the panic-handler flags stay set so the
    // caller can fall back to restoring with raw escape sequences.
    drop(callback);

    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[cfg(test)]
mod test {
    use tempfile::tempdir;
    use tokio::{sync::oneshot, time::Instant};
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_style::ColorConfig;

    use super::*;
    use crate::{
        app::{App, mouse_event},
        event::{Event, OutputLogs, TaskResult},
        handle::TuiSender,
        preferences::PreferenceLoader,
        task::TaskState,
    };

    fn running<W>(app: &App<W>) -> usize {
        app.tasks
            .displayed()
            .filter(|(_, state)| matches!(state, TaskState::Running))
            .count()
    }

    fn finished<W>(app: &App<W>) -> usize {
        app.tasks
            .displayed()
            .filter(|(_, state)| matches!(state, TaskState::Finished { .. }))
            .count()
    }

    #[test]
    fn record_restore_error_keeps_first_error_and_continues() {
        let mut first_error = None;
        record_restore_error(&mut first_error, Ok(()));
        assert!(first_error.is_none());

        record_restore_error(&mut first_error, Err(io::Error::other("first")));
        record_restore_error(&mut first_error, Err(io::Error::other("second")));
        record_restore_error(&mut first_error, Ok(()));

        let err = first_error.expect("error should be recorded");
        assert_eq!(err.to_string(), "first");
    }

    #[test]
    fn test_should_start_terminal_on_cache_miss() {
        // Cache miss should trigger terminal start
        let miss_event = Event::Status {
            output_logs: OutputLogs::Full,
            task: "task-a".to_string(),
            status: "building".to_string(),
            // This includes cache bypasses via `--force`
            result: CacheResult::Miss,
        };
        assert!(
            should_start_terminal(&miss_event),
            "terminal should start on cache miss"
        );
    }

    #[test]
    fn test_should_not_start_terminal_on_cache_hit() {
        // Cache hit should NOT trigger terminal start
        let hit_event = Event::Status {
            output_logs: OutputLogs::Full,
            task: "task-a".to_string(),
            status: "cached".to_string(),
            result: CacheResult::Hit,
        };
        assert!(
            !should_start_terminal(&hit_event),
            "terminal should NOT start on cache hit"
        );
    }

    #[test]
    fn test_should_start_terminal_on_update_tasks() {
        // UpdateTasks should trigger terminal start (this event is only sent
        // in watch mode, where the TUI must always render)
        let update_event = Event::UpdateTasks {
            tasks: vec!["task-a".to_string()],
        };
        assert!(
            should_start_terminal(&update_event),
            "terminal should start on UpdateTasks event (watch mode)"
        );
    }

    #[test]
    fn test_should_not_start_terminal_on_other_events() {
        // Other events should NOT trigger terminal start
        let start_event = Event::StartTask {
            task: "task-a".to_string(),
            output_logs: OutputLogs::Full,
        };
        assert!(
            !should_start_terminal(&start_event),
            "terminal should NOT start on StartTask event"
        );

        let end_event = Event::EndTask {
            task: "task-a".to_string(),
            result: TaskResult::Success,
        };
        assert!(
            !should_start_terminal(&end_event),
            "terminal should NOT start on EndTask event"
        );
    }

    #[test]
    fn stream_toggle_cancels_selection_drag_and_autoscroll() -> Result<(), Error> {
        use crossterm::event::{MouseButton, MouseEventKind};

        let repo_root_tmp = tempdir().map_err(|source| crate::Error::Io {
            operation: "stream_toggle_cancels_selection_drag_and_autoscroll",
            source,
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let mut app: App<Box<dyn io::Write + Send>> = App::new_for_test(
            10,
            80,
            vec!["app-a".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        let pane_column = app.size.task_list_width();

        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            2,
            pane_column,
        ))?;
        app.handle_mouse(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            0,
            pane_column,
        ))?;
        assert!(app.selection_autoscroll.is_some());

        let mut terminal = None;
        let mut display = DisplayState::Inactive;
        let sink = Arc::new(TerminalSink::with_writers(
            ColorConfig::new(true),
            false,
            false,
            std::io::sink(),
            std::io::sink(),
        ));
        let mut screen = sink.try_acquire_screen().expect("screen is free");
        handle_toggle_stream(
            &mut terminal,
            &mut display,
            &mut app,
            &mut screen,
            &StreamScope::All,
            ColorConfig::new(true),
        )?;

        assert!(app.selection_drag_task.is_none());
        assert!(app.selection_autoscroll.is_none());
        assert!(!app.get_full_task()?.is_selecting());
        Ok(())
    }

    #[tokio::test]
    async fn stop_drains_queued_task_output_before_cleanup() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| crate::Error::Io {
            operation: "stop_drains_queued_task_output_before_cleanup",
            source,
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Box<dyn io::Write + Send>> = App::new_for_test(
            100,
            100,
            vec!["app-a#dev".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        let (sender, mut receiver) = TuiSender::new();

        sender.start_task("app-a#dev".to_string(), OutputLogs::Full);
        sender
            .output("app-a#dev".to_string(), b"before stop\n".to_vec())
            .expect("task output should enqueue");
        sender
            .output("app-a#dev".to_string(), b"after stop\n".to_vec())
            .expect("task output should enqueue");
        sender.end_task("app-a#dev".to_string(), TaskResult::Success);

        let (callback_tx, _callback_rx) = oneshot::channel();
        update(&mut app, Event::Stop(callback_tx), None)?;
        let mut terminal = None;
        let mut last_render = Instant::now();
        drain_after_stop(
            &mut terminal,
            DisplayState::Inactive,
            &mut app,
            &mut receiver,
            &mut last_render,
        )
        .await?;

        assert!(app.done);
        assert_eq!(
            app.tasks
                .displayed()
                .filter(|(_, state)| matches!(state, TaskState::Running))
                .count(),
            0
        );
        assert_eq!(
            app.tasks.get("app-a#dev").unwrap().state(),
            TaskState::Finished {
                result: TaskResult::Success
            }
        );
        let output = String::from_utf8(
            app.tasks
                .get("app-a#dev")
                .unwrap()
                .output()
                .parser
                .format_screen_vt()
                .expect("format screen"),
        )
        .unwrap();
        assert!(output.contains("before stop"));
        assert!(output.contains("after stop"));

        Ok(())
    }
    /// Regression test for watch mode hanging when all tasks hit cache.
    ///
    /// Before the fix, `should_start_terminal` only matched
    /// `CacheResult::Miss`. In watch mode the TUI is never stopped between
    /// runs, so when every task was a cache hit the terminal was never
    /// initialized and the user saw a blank screen with a cursor (appearing
    /// to hang). The fix makes `should_start_terminal` also match
    /// `UpdateTasks` (only sent in watch mode) so the TUI always renders.
    ///
    /// This test replays the exact event sequence that watch mode produces when
    /// all tasks hit cache, verifying:
    /// 1. `should_start_terminal` fires on the `UpdateTasks` event
    /// 2. The app correctly processes all subsequent cache-hit events
    /// 3. The app is NOT marked done (watch mode keeps running)
    #[test]
    fn test_watch_mode_all_cache_hits_does_not_hang() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| crate::Error::Io {
            operation: "test_watch_mode_all_cache_hits_does_not_hang",
            source,
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let tasks = vec!["build#app-a".to_string(), "build#app-b".to_string()];

        let mut app: App<Vec<u8>> = App::new_for_test(
            100,
            100,
            tasks.clone(),
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Simulate the watch mode event sequence for an all-cache-hit run.
        // In watch mode, execute_run sends UpdateTasks before spawning the run.
        let update_event = Event::UpdateTasks {
            tasks: tasks.clone(),
        };
        assert!(
            super::should_start_terminal(&update_event),
            "UpdateTasks must trigger terminal initialization in watch mode"
        );

        // The run proceeds: each task gets StartTask, Status(Hit), EndTask(CacheHit).
        for task in &tasks {
            app.start_task(task, OutputLogs::Full)?;
            app.set_status(
                task.clone(),
                "cached".to_string(),
                CacheResult::Hit,
                OutputLogs::Full,
            )?;
            app.finish_task(task, TaskResult::CacheHit)?;
        }

        // All tasks finished with cache hits
        assert_eq!(finished(&app), 2);
        assert_eq!(running(&app), 0);

        // In watch mode, the TUI must NOT be marked done after a run completes
        // (the visitor skips sending Event::Stop when is_watch=true).
        assert!(
            !app.done,
            "app must not be done after a watch run completes — it waits for file changes"
        );

        Ok(())
    }

    #[tokio::test]
    async fn pane_size_publishes_initial_debounced_resize_and_sidebar_toggle() -> Result<(), Error>
    {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        use crate::{SizeInfo, event::PaneSize};

        let repo_root_tmp = tempdir().map_err(|source| crate::Error::Io {
            operation: "pane_size_publishes_initial_debounced_resize_and_sidebar_toggle",
            source,
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let tasks = vec!["app-a#dev".to_string()];
        let mut app: App<Box<dyn io::Write + Send>> = App::new_for_test(
            24,
            100,
            tasks.clone(),
            PreferenceLoader::new(&repo_root),
            2048,
        );

        let initial_size_info = SizeInfo::new(24, 100, tasks.iter().map(String::as_str));
        let expected_initial = PaneSize {
            rows: 22,
            cols: initial_size_info.pane_cols_with_sidebar(true),
        };
        let resized_size_info = SizeInfo::new(40, 140, tasks.iter().map(String::as_str));
        let expected_resized = PaneSize {
            rows: 38,
            cols: resized_size_info.pane_cols_with_sidebar(true),
        };
        let expected_without_sidebar = PaneSize {
            rows: 38,
            cols: 139,
        };

        let (sender, receiver) = TuiSender::new();
        let mut pane_size_rx = sender.subscribe_pane_size();
        let mut second_pane_size_rx = sender.subscribe_pane_size();
        assert_eq!(*pane_size_rx.borrow(), None);

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async move {
                let sink = Arc::new(TerminalSink::with_writers(
                    ColorConfig::new(true),
                    false,
                    false,
                    std::io::sink(),
                    std::io::sink(),
                ));
                let mut screen = sink.try_acquire_screen().expect("screen is free");
                let (crossterm_tx, crossterm_rx) = mpsc::channel(16);

                // `App` owns `!Send` terminal parser state, so drive it on `LocalSet`.
                let handle = tokio::task::spawn_local(async move {
                    let mut terminal = None;
                    let mut display = DisplayState::Inactive;
                    let mut raw_mode_enabled = false;
                    let callback = run_app_inner(
                        &mut terminal,
                        &mut display,
                        &mut raw_mode_enabled,
                        &mut app,
                        receiver,
                        crossterm_rx,
                        ColorConfig::new(true),
                        None,
                        &mut screen,
                    )
                    .await?;
                    // Drop the stop callback here so `sender.stop().await` unblocks
                    // without waiting for `handle.await`.
                    drop(callback);
                    Ok::<(), Error>(())
                });

                tokio::time::timeout(Duration::from_secs(2), pane_size_rx.changed())
                    .await
                    .expect("initial pane size notification timed out")
                    .expect("pane size watch should stay open");
                assert_eq!(*pane_size_rx.borrow_and_update(), Some(expected_initial));

                crossterm_tx
                    .send(crossterm::event::Event::Resize(120, 30))
                    .await
                    .expect("send first resize");
                crossterm_tx
                    .send(crossterm::event::Event::Resize(140, 40))
                    .await
                    .expect("send second resize");

                tokio::time::timeout(Duration::from_secs(2), pane_size_rx.changed())
                    .await
                    .expect("debounced resize notification timed out")
                    .expect("pane size watch should stay open");
                assert_eq!(*pane_size_rx.borrow_and_update(), Some(expected_resized));

                crossterm_tx
                    .send(crossterm::event::Event::Key(KeyEvent::new(
                        KeyCode::Char('H'),
                        KeyModifiers::SHIFT,
                    )))
                    .await
                    .expect("send sidebar toggle");

                tokio::time::timeout(Duration::from_secs(2), pane_size_rx.changed())
                    .await
                    .expect("sidebar toggle notification timed out")
                    .expect("pane size watch should stay open");
                assert_eq!(
                    *pane_size_rx.borrow_and_update(),
                    Some(expected_without_sidebar)
                );
                assert_eq!(
                    *second_pane_size_rx.borrow_and_update(),
                    Some(expected_without_sidebar)
                );

                sender.start_task("app-a#dev".to_string(), OutputLogs::Full);
                sender
                    .output("app-a#dev".to_string(), b"hello\n".to_vec())
                    .expect("task output should enqueue");
                assert_eq!(sender.pane_size().await, Some(expected_without_sidebar));
                assert!(
                    !pane_size_rx
                        .has_changed()
                        .expect("pane size watch should stay open"),
                    "non-resize events must not trigger a pane size change notification"
                );

                sender.stop().await;
                handle.await.expect("run_app_inner task did not panic")?;

                assert!(
                    pane_size_rx.changed().await.is_err(),
                    "watch channel should close once AppReceiver is dropped"
                );
                assert!(
                    second_pane_size_rx.changed().await.is_err(),
                    "another pane-size subscriber should also observe channel closure"
                );

                Ok::<(), Error>(())
            })
            .await
    }
}
