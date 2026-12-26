use turborepo_auth::{LogoutOptions, logout as auth_logout};
use turborepo_telemetry::events::{EventBuilder, command::CommandEventBuilder};

use crate::{
    cli::{CliCommand, Error},
    commands::ConfigCtx,
};

/// Logs out of the current Turborepo session.
pub(crate) struct Logout {
    pub invalidate: Option<bool>,
}

impl CliCommand for Logout {
    type Context = ConfigCtx;
    const NAME: &'static str = "logout";

    async fn run(self, base: ConfigCtx, event: CommandEventBuilder) -> Result<i32, Error> {
        event.track_ui_mode(base.ui_mode());
        let event_child = event.child();
        logout(&base, self.invalidate.unwrap_or(true), event_child).await?;
        Ok(0)
    }
}

async fn logout(
    base: &ConfigCtx,
    invalidate: bool,
    _telemetry: CommandEventBuilder,
) -> Result<(), Error> {
    auth_logout(&LogoutOptions {
        color_config: base.color_config,
        api_client: base.api_client()?,
        invalidate,
    })
    .await
    .map_err(Error::from)
}
