use std::io;

use portable_pty::MasterPty as PtyController;
use tokio::sync::{mpsc, watch};
use tracing::{debug, trace};

use super::{ChildExit, ChildHandle, ShutdownStyle};
use crate::PtySize;

/// The structure that holds logic regarding interacting with the underlying
/// child process
#[derive(Debug)]
pub(super) struct ChildStateManager {
    pub(super) shutdown_style: ShutdownStyle,
    pub(super) exit_tx: watch::Sender<Option<ChildExit>>,
    pub(super) shutdown_initiated: bool,
}

#[derive(Clone, Debug)]
pub(super) struct ChildCommandChannel(pub(super) mpsc::UnboundedSender<ChildCommand>);

impl ChildCommandChannel {
    pub(super) fn new() -> (Self, mpsc::UnboundedReceiver<ChildCommand>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (ChildCommandChannel(tx), rx)
    }

    pub(crate) fn shutdown(
        &self,
        shutdown_style: ShutdownStyle,
    ) -> Result<(), mpsc::error::SendError<ChildCommand>> {
        self.0.send(ChildCommand::Shutdown(shutdown_style))
    }

    pub(crate) fn kill(&self) -> Result<(), mpsc::error::SendError<ChildCommand>> {
        self.0.send(ChildCommand::Kill)
    }

    pub(crate) fn resize(&self, size: PtySize) -> Result<(), mpsc::error::SendError<ChildCommand>> {
        self.0.send(ChildCommand::Resize(size))
    }
}

pub(super) enum ChildCommand {
    Shutdown(ShutdownStyle),
    Kill,
    Resize(PtySize),
}

impl ChildStateManager {
    pub(super) async fn handle_shutdown(
        &self,
        shutdown_style: ShutdownStyle,
        command_rx: &mut mpsc::UnboundedReceiver<ChildCommand>,
        child: &mut ChildHandle,
        controller: Option<Box<dyn PtyController + Send>>,
    ) {
        match shutdown_style {
            ShutdownStyle::Graceful(_) => debug!("stopping child process"),
            ShutdownStyle::Kill => debug!("killing child process"),
        }
        let exit = shutdown_style.process(child, command_rx).await;
        trace!("sending child exit after shutdown");
        self.exit_tx.send(Some(exit)).ok();
        drop(controller);
    }

    pub(super) async fn handle_child_exit(&self, status: io::Result<Option<i32>>) {
        if self.shutdown_initiated {
            return;
        }

        debug!("child process exited normally");
        let child_exit = match status {
            Ok(Some(c)) => ChildExit::Finished(Some(c)),
            Ok(None) => ChildExit::KilledExternal,
            Err(_e) => ChildExit::Failed,
        };

        trace!("sending child exit");
        self.exit_tx.send(Some(child_exit)).ok();
    }
}
