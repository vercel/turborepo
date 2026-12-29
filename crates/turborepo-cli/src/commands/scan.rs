use tracing::warn;
use turborepo_telemetry::events::command::CommandEventBuilder;

use crate::cli::{CliCommand, Error as CliError};

/// Reports that the removed `scan` command is deprecated and fails.
pub(crate) struct Scan;

impl CliCommand for Scan {
    type Context = ();
    const NAME: &'static str = "scan";

    async fn run(self, (): (), _event: CommandEventBuilder) -> Result<i32, CliError> {
        warn!("`turbo scan` is deprecated and will be removed in a future major version.");
        Ok(1)
    }
}
