use turborepo_telemetry::events::command::CommandEventBuilder;

use crate::cli::{Args, CliCommand, CompletionShell, Error as CliError};

/// Writes the autocompletion script for the requested shell.
pub(crate) struct Completion {
    pub shell: CompletionShell,
}

impl CliCommand for Completion {
    type Context = ();
    const NAME: &'static str = "completion";

    async fn run(self, (): (), _event: CommandEventBuilder) -> Result<i32, CliError> {
        turborepo_stdio::stdout!("{}", Args::completion_script(self.shell.into()));
        Ok(0)
    }
}
