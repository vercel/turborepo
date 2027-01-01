use turborepo_json_rewrite::unset_path;
use turborepo_style::GREY;
use turborepo_telemetry::events::command::CommandEventBuilder;

use crate::{
    cli::{self, CliCommand},
    commands::ConfigCtx,
    config,
};

fn unlink_remote_caching(base: &ConfigCtx) -> Result<(), cli::Error> {
    let needs_disabling =
        base.api_client_opts().team_id.is_some() || base.api_client_opts().team_slug.is_some();

    let output = if needs_disabling {
        let local_config_path = base.local_config_path();

        let before = local_config_path
            .read_existing_to_string()
            .map_err(|error| config::Error::FailedToReadConfig {
                config_path: local_config_path.clone(),
                error,
            })?
            .unwrap_or_else(|| String::from("{}"));
        let no_id = unset_path(&before, &["teamid"], false)?.unwrap_or(before);
        let no_slug = unset_path(&no_id, &["teamslug"], false)?.unwrap_or(no_id);

        local_config_path
            .ensure_dir()
            .map_err(|error| config::Error::FailedToSetConfig {
                config_path: local_config_path.clone(),
                error,
            })?;

        local_config_path
            .create_with_contents(no_slug)
            .map_err(|error| config::Error::FailedToSetConfig {
                config_path: local_config_path.clone(),
                error,
            })?;

        "> Disabled Remote Caching"
    } else {
        "> No Remote Caching config found"
    };

    turborepo_stdio::stdoutln!("{}", base.color_config.apply(GREY.apply_to(output)));

    Ok(())
}

/// Unlinks the current directory from a Vercel organization.
pub(crate) struct Unlink;

/// The test-run early return or the configuration the unlink command reads.
pub(crate) enum UnlinkContext {
    TestRun,
    Config(Box<ConfigCtx>),
}

impl CliCommand for Unlink {
    type Context = UnlinkContext;
    const NAME: &'static str = "unlink";

    async fn run(
        self,
        context: UnlinkContext,
        event: CommandEventBuilder,
    ) -> Result<i32, cli::Error> {
        let base = match context {
            UnlinkContext::TestRun => {
                turborepo_stdio::stdoutln!("Unlink test run successful");
                return Ok(0);
            }
            UnlinkContext::Config(base) => *base,
        };
        event.track_ui_mode(base.ui_mode());
        unlink(&base)?;
        Ok(0)
    }
}

pub(crate) fn unlink(base: &ConfigCtx) -> Result<(), cli::Error> {
    unlink_remote_caching(base)?;
    Ok(())
}
