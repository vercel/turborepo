use std::sync::Arc;

use turborepo_query_api::QueryServer;
use turborepo_shim::Handoff;
use turborepo_telemetry::events::command::CommandEventBuilder;
use turborepo_tracing::TurboSubscriber;
use turborepo_watch::WatchClient;

use crate::{
    cli::{self, Args, CliCommand, ExecutionArgs, error},
    commands::{RunCtx, managed},
};

/// Watches the repository and reruns affected tasks on changes.
pub(crate) struct Watch<'a> {
    pub execution_args: ExecutionArgs,
    pub experimental_write_cache: bool,
    pub args: &'a Args,
    pub query_server: Option<Arc<dyn QueryServer>>,
    pub logger: &'a TurboSubscriber,
    pub handoff: &'a Handoff,
}

impl CliCommand for Watch<'_> {
    type Context = RunCtx;
    const NAME: &'static str = "watch";

    async fn run(self, base: RunCtx, event: CommandEventBuilder) -> Result<i32, cli::Error> {
        event.track_ui_mode(base.ui_mode());
        self.args.track_execution_config_flags(&event);

        if self.execution_args.tasks.is_empty() {
            error::print_potential_tasks(
                error::potential_tasks(&base, event).await?,
                base.color_config,
            );
            return Ok(1);
        }

        // Like `turbo run`: activate managed tools before any discovery,
        // and reselect them for every rerun so drift fails with guidance.
        let input = base.managed_builder_input()?;
        let select_managed: turborepo_watch::ManagedSelector = {
            // Drop the startup RootConfig so watch reruns reload root
            // configuration edits from disk.
            let base = base.clone().with_root_config(None);
            Box::new(move || managed::select(&base))
        };
        let verbosity: u8 = self.args.verbosity.into();
        let mut client = WatchClient::new(
            input,
            select_managed,
            self.experimental_write_cache,
            event,
            self.query_server,
            self.logger,
            verbosity,
            self.handoff.global_warning().map(str::to_owned),
        )
        .await?;
        match client.start().await {
            Ok(()) => {}
            Err(turborepo_watch::Error::SignalInterrupt) => {
                // Normal shutdown via Ctrl+C — not an error.
            }
            Err(e) => {
                client.shutdown().await;
                return Err(e.into());
            }
        }
        client.shutdown().await;
        Ok(0)
    }
}
