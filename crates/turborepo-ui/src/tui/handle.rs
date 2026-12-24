use tokio::sync::{mpsc, oneshot, watch};

use super::{
    Error, Event, TaskResult,
    event::{CacheResult, OutputLogs, PaneSize},
};

/// Struct for sending app events to TUI rendering
#[derive(Debug, Clone)]
pub struct TuiSender {
    primary: mpsc::UnboundedSender<Event>,
    pane_size: watch::Receiver<Option<PaneSize>>,
}

/// Struct for receiving app events
pub struct AppReceiver {
    primary: mpsc::UnboundedReceiver<Event>,
    pane_size: watch::Sender<Option<PaneSize>>,
}

impl TuiSender {
    /// Create a new channel for sending app events.
    ///
    /// AppSender is meant to be held by the actual task runner
    /// AppReceiver should be passed to `crate::tui::run_app`
    pub fn new() -> (Self, AppReceiver) {
        let (primary, receiver) = mpsc::unbounded_channel();
        let (pane_size_tx, pane_size_rx) = watch::channel(None);
        (
            Self {
                primary,
                pane_size: pane_size_rx,
            },
            AppReceiver {
                primary: receiver,
                pane_size: pane_size_tx,
            },
        )
    }
}

impl TuiSender {
    /// Test-only constructor that wraps an existing channel sender
    /// without spawning a tick task.
    #[cfg(test)]
    pub(crate) fn new_for_test(sender: mpsc::UnboundedSender<Event>) -> Self {
        Self {
            primary: sender,
            pane_size: watch::channel(None).1,
        }
    }

    pub fn log_event(&self, event: turborepo_log::LogEvent) {
        self.primary.send(Event::LogEvent(event)).ok();
    }

    pub fn start_task(&self, task: String, output_logs: OutputLogs) {
        self.primary
            .send(Event::StartTask { task, output_logs })
            .ok();
    }

    pub fn end_task(&self, task: String, result: TaskResult) {
        self.primary.send(Event::EndTask { task, result }).ok();
    }

    pub fn status(
        &self,
        task: String,
        status: String,
        result: CacheResult,
        output_logs: OutputLogs,
    ) {
        // Ratatui does not render ANSI escape codes in the status, so strip
        // them here, where every producer's status becomes a `Status` event.
        let status = console::strip_ansi_codes(&status).into_owned();
        self.primary
            .send(Event::Status {
                task,
                status,
                result,
                output_logs,
            })
            .ok();
    }

    /// Send a task's stdin to the terminal UI, returning the handle when the
    /// terminal UI is already gone.
    ///
    /// A send on a closed channel drops the writer it carried, and a task
    /// whose stdin is dropped sees the end of its input.
    pub fn offer_stdin(
        &self,
        task: String,
        stdin: Box<dyn std::io::Write + Send>,
    ) -> Option<Box<dyn std::io::Write + Send>> {
        match self.primary.send(Event::SetStdin { task, stdin }) {
            Ok(()) => None,
            Err(mpsc::error::SendError(Event::SetStdin { stdin, .. })) => Some(stdin),
            Err(mpsc::error::SendError(_)) => unreachable!("only sends Event::SetStdin"),
        }
    }

    /// Stop rendering TUI and restore terminal to default configuration
    pub async fn stop(&self) {
        let (callback_tx, callback_rx) = oneshot::channel();
        // Send stop event, if receiver has dropped ignore error as
        // it'll be a no-op.
        self.primary.send(Event::Stop(callback_tx)).ok();
        // Wait for callback to be sent or the channel closed.
        callback_rx.await.ok();
    }

    /// Update the list of tasks displayed in the TUI
    pub fn update_tasks(&self, tasks: Vec<String>) -> Result<(), crate::Error> {
        Ok(self
            .primary
            .send(Event::UpdateTasks { tasks })
            .map_err(|err| Error::Mpsc(err.to_string()))?)
    }

    pub fn output(&self, task: String, output: Vec<u8>) -> Result<(), crate::Error> {
        Ok(self
            .primary
            .send(Event::TaskOutput { task, output })
            .map_err(|err| Error::Mpsc(err.to_string()))?)
    }

    /// Restart the list of tasks displayed in the TUI
    pub fn restart_tasks(&self, tasks: Vec<String>) -> Result<(), crate::Error> {
        Ok(self
            .primary
            .send(Event::RestartTasks { tasks })
            .map_err(|err| Error::Mpsc(err.to_string()))?)
    }

    /// Fetches the size of the terminal pane
    pub async fn pane_size(&self) -> Option<PaneSize> {
        let (callback_tx, callback_rx) = oneshot::channel();
        // Send query, if no receiver to handle the request return None
        self.primary.send(Event::PaneSizeQuery(callback_tx)).ok()?;
        // Wait for callback to be sent
        callback_rx.await.ok()
    }

    pub fn subscribe_pane_size(&self) -> watch::Receiver<Option<PaneSize>> {
        self.pane_size.clone()
    }
}

impl AppReceiver {
    pub fn close(&mut self) {
        self.primary.close();
    }

    /// Receive an event, producing a tick event if no events are rec eived by
    /// the deadline.
    pub async fn recv(&mut self) -> Option<Event> {
        self.primary.recv().await
    }

    pub(super) fn publish_pane_size(&self, size: PaneSize) {
        self.pane_size.send_if_modified(|current| {
            if *current == Some(size) {
                false
            } else {
                *current = Some(size);
                true
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use super::*;

    #[tokio::test]
    async fn stop_returns_when_the_tui_receiver_is_gone() {
        let (sender, receiver) = TuiSender::new();
        drop(receiver);

        tokio::time::timeout(Duration::from_secs(1), sender.stop())
            .await
            .expect("stop must not wait for a render thread that is already gone");
    }

    #[test]
    fn offer_stdin_returns_the_handle_when_the_tui_receiver_is_gone() {
        struct DropTracked(Arc<AtomicBool>);

        impl std::io::Write for DropTracked {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl Drop for DropTracked {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let (sender, receiver) = TuiSender::new();
        drop(receiver);

        let dropped = Arc::new(AtomicBool::new(false));
        let returned = sender
            .offer_stdin(
                "web#dev".to_string(),
                Box::new(DropTracked(dropped.clone())),
            )
            .expect("a gone terminal UI hands the stdin handle back");
        assert!(
            !dropped.load(Ordering::SeqCst),
            "the handle must stay alive"
        );
        drop(returned);
        assert!(
            dropped.load(Ordering::SeqCst),
            "the caller now owns the handle"
        );
    }
}
