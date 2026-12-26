use std::io;

use tokio::sync::oneshot;
use tracing::debug;

use super::{Error, Event, app::App, event::Direction};

/// Apply one event to the terminal UI's state.
pub(super) fn update(
    app: &mut App<Box<dyn io::Write + Send>>,
    event: Event,
    interrupt: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<Option<oneshot::Sender<()>>, Error> {
    match event {
        Event::LogEvent(log_event) => {
            app.log_events.push(log_event);
        }
        Event::StartTask { task, output_logs } => {
            ignore_unknown_task(app.start_task(&task, output_logs))?;
        }
        Event::TaskOutput { task, output } => {
            ignore_unknown_task(app.process_output(&task, &output))?;
        }
        Event::Status {
            task,
            status,
            result,
            output_logs,
        } => {
            ignore_unknown_task(app.set_status(task, status, result, output_logs))?;
        }
        Event::Interrupt => {
            if let Some(interrupt) = interrupt {
                interrupt();
            } else {
                debug!("unable to notify interrupt handler, shutting down");
                app.done = true;
            }
        }
        Event::Stop(callback) => {
            debug!("shutting down due to message");
            return Ok(Some(callback));
        }
        Event::EndTask { task, result } => {
            ignore_unknown_task(app.finish_task(&task, result))?;
        }
        Event::Up => {
            app.previous();
        }
        Event::Down => {
            app.next();
        }
        Event::ScrollUp => {
            app.pin_selection();
            app.scroll_terminal_output(Direction::Up, false)?;
        }
        Event::ScrollDown => {
            app.pin_selection();
            app.scroll_terminal_output(Direction::Down, false)?;
        }
        Event::PageUp => {
            app.pin_selection();
            app.scroll_terminal_output_by_page(Direction::Up)?;
        }
        Event::PageDown => {
            app.pin_selection();
            app.scroll_terminal_output_by_page(Direction::Down)?;
        }
        Event::JumpToLogsTop => {
            app.pin_selection();
            app.jump_to_logs_top()?;
        }
        Event::JumpToLogsBottom => {
            app.pin_selection();
            app.jump_to_logs_bottom()?;
        }
        Event::ClearLogs => {
            app.clear_task_logs()?;
        }
        Event::EnterInteractive => {
            app.pin_selection();
            app.interact()?;
        }
        Event::ExitInteractive => {
            app.pin_selection();
            app.interact()?;
        }
        Event::TogglePinnedTask => {
            app.update_task_selection_pinned_state()?;
        }
        Event::ToggleSidebar => {
            app.update_sidebar_toggle();
        }
        // Stream toggles are handled in the render loop (they have terminal
        // and sink side effects); nothing to do at the `App` level.
        Event::ToggleStream { .. } => {}
        Event::ToggleHelpPopup => {
            app.showing_help_popup = !app.showing_help_popup;
        }
        Event::ToggleLogPanel => {
            app.showing_log_panel = !app.showing_log_panel;
        }
        Event::Input { bytes } => {
            app.forward_input(&bytes)?;
        }
        Event::SetStdin { task, stdin } => {
            ignore_unknown_task(app.insert_stdin(&task, Some(stdin)))?;
        }
        Event::UpdateTasks { tasks } => {
            app.update_tasks(tasks)?;
        }
        Event::Mouse(m) => {
            app.handle_mouse(m)?;
        }
        Event::CopySelection => {
            app.copy_selection()?;
        }
        Event::RestartTasks { tasks } => {
            app.restart_tasks(tasks)?;
        }
        Event::Resize { rows, cols } => {
            app.resize(rows, cols);
        }
        Event::SearchEnter => {
            app.enter_search()?;
        }
        Event::SearchExit { restore_scroll } => {
            app.exit_search(restore_scroll);
        }
        Event::SearchLock => {
            app.lock_search();
        }
        Event::SearchScroll { direction } => {
            app.search_scroll(direction)?;
        }
        Event::SearchEnterChar(c) => {
            app.search_enter_char(c)?;
        }
        Event::SearchBackspace => {
            app.search_remove_char()?;
        }
        Event::PaneSizeQuery(callback) => {
            // If caller has already hung up do nothing
            callback.send(app.pane_size()).ok();
        }
    }
    Ok(None)
}

/// Drop an event for a task the terminal UI does not have.
///
/// Task events can name a task this TUI never learned about: a concurrent watch
/// run can still be finishing, and an event can race the `UpdateTasks` that
/// removed the task. None of them is a reason to end the terminal UI and lose
/// the run.
fn ignore_unknown_task(result: Result<(), Error>) -> Result<(), Error> {
    match result {
        Err(Error::TaskNotFound { name }) => {
            debug!("ignoring event for unknown task {name}");
            Ok(())
        }
        result => result,
    }
}

#[cfg(test)]
mod test {
    use std::{
        io::{self, Write},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use tempfile::tempdir;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_log::CacheOutcome;

    use super::*;
    use crate::{
        app::App,
        event::{Event, OutputLogs, TaskResult},
        preferences::PreferenceLoader,
        task::TaskState,
    };

    fn app(tasks: &[&str]) -> App<Box<dyn Write + Send>> {
        let repo_root_tmp = tempdir().expect("tempdir");
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        App::new_for_test(
            100,
            100,
            tasks.iter().map(|task| (*task).to_owned()).collect(),
            PreferenceLoader::new(&repo_root),
            2048,
        )
    }

    fn displayed(app: &App<Box<dyn Write + Send>>) -> Vec<String> {
        app.tasks
            .names_in_displayed_order()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn test_log_event_reaches_app() -> Result<(), Error> {
        let mut app = app(&["a"]);

        assert!(app.log_events.is_empty());

        let event = turborepo_log::LogEvent::new(
            turborepo_log::Level::Warn,
            turborepo_log::Source::turbo(turborepo_log::Subsystem::Scm),
            "something went wrong",
        );
        update(&mut app, Event::LogEvent(event), None)?;

        assert_eq!(app.log_events.len(), 1);
        assert_eq!(app.log_events[0].message(), "something went wrong");
        assert_eq!(app.log_events[0].level(), turborepo_log::Level::Warn);

        Ok(())
    }

    #[test]
    fn events_keep_running_tasks_in_start_order_and_finished_last() -> Result<(), Error> {
        let mut app = app(&["a", "b", "c"]);

        update(
            &mut app,
            Event::StartTask {
                task: "c".into(),
                output_logs: OutputLogs::Full,
            },
            None,
        )?;
        update(
            &mut app,
            Event::StartTask {
                task: "b".into(),
                output_logs: OutputLogs::Full,
            },
            None,
        )?;
        update(
            &mut app,
            Event::EndTask {
                task: "b".into(),
                result: TaskResult::Success,
            },
            None,
        )?;

        assert_eq!(displayed(&app), ["c", "a", "b"]);
        assert_eq!(
            app.tasks.get("b").unwrap().state(),
            TaskState::Finished {
                result: TaskResult::Success
            }
        );
        Ok(())
    }

    #[test]
    fn interrupt_event_notifies_the_signal_handler_once() -> Result<(), Error> {
        let mut app = app(&["a"]);
        let interruptions = Arc::new(AtomicUsize::new(0));
        let counter = interruptions.clone();
        let interrupt = move || {
            counter.fetch_add(1, Ordering::SeqCst);
        };

        update(&mut app, Event::Interrupt, Some(&interrupt))?;

        assert_eq!(interruptions.load(Ordering::SeqCst), 1);
        assert!(
            !app.done,
            "the signal handler decides when the run ends, not the key press"
        );
        Ok(())
    }

    #[test]
    fn interrupt_event_without_a_handler_stops_the_terminal_ui() -> Result<(), Error> {
        let mut app = app(&["a"]);

        update(&mut app, Event::Interrupt, None)?;

        assert!(app.done);
        Ok(())
    }

    #[test]
    fn events_for_unknown_tasks_do_not_end_the_terminal_ui() -> Result<(), Error> {
        let mut app = app(&["a"]);

        update(
            &mut app,
            Event::StartTask {
                task: "missing".into(),
                output_logs: OutputLogs::Full,
            },
            None,
        )?;
        update(
            &mut app,
            Event::Status {
                task: "missing".into(),
                status: "building".into(),
                result: CacheOutcome::Miss,
                output_logs: OutputLogs::Full,
            },
            None,
        )?;
        update(
            &mut app,
            Event::TaskOutput {
                task: "missing".into(),
                output: b"output nobody asked for".to_vec(),
            },
            None,
        )?;
        update(
            &mut app,
            Event::SetStdin {
                task: "missing".into(),
                stdin: Box::new(io::sink()),
            },
            None,
        )?;
        update(
            &mut app,
            Event::EndTask {
                task: "missing".into(),
                result: TaskResult::Success,
            },
            None,
        )?;

        assert!(!app.done, "an unknown task must not end the terminal UI");
        assert_eq!(displayed(&app), ["a"]);

        // The tasks the terminal UI does know still take their events.
        update(
            &mut app,
            Event::StartTask {
                task: "a".into(),
                output_logs: OutputLogs::Full,
            },
            None,
        )?;
        assert_eq!(app.tasks.get("a").unwrap().state(), TaskState::Running);

        Ok(())
    }

    #[test]
    fn stop_hands_back_its_callback_after_unknown_task_events() -> Result<(), Error> {
        let mut app = app(&["a"]);

        update(
            &mut app,
            Event::TaskOutput {
                task: "missing".into(),
                output: b"stray".to_vec(),
            },
            None,
        )?;
        let (callback_tx, _callback_rx) = tokio::sync::oneshot::channel();
        let callback = update(&mut app, Event::Stop(callback_tx), None)?;

        assert!(callback.is_some(), "a stop still reaches its caller");

        Ok(())
    }
}
