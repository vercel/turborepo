use turborepo_style::{BOLD, BOLD_GREEN, BOLD_RED, color};
use turborepo_telemetry::{
    config::TelemetryConfig,
    events::{EventBuilder, command::CommandEventBuilder},
};

use super::ConfigCtx;
use crate::cli::{CliCommand, Error as CliError, TelemetryCommand};

/// Enables, disables, or reports anonymous telemetry.
pub(crate) struct Telemetry {
    pub command: Option<TelemetryCommand>,
}

impl CliCommand for Telemetry {
    type Context = ConfigCtx;
    const NAME: &'static str = "telemetry";

    async fn run(self, base: ConfigCtx, event: CommandEventBuilder) -> Result<i32, CliError> {
        event.track_ui_mode(base.ui_mode());
        let child_event = event.child();
        configure(&self.command, &base, child_event);
        Ok(0)
    }
}

fn log_status(config: TelemetryConfig, base: &ConfigCtx) {
    let status = config.is_enabled();
    match status {
        true => {
            turborepo_stdio::stdoutln!(
                "\nStatus: {}",
                base.color_config.apply(BOLD_GREEN.apply_to("Enabled"))
            );
            turborepo_stdio::stdoutln!(
                "\nTurborepo telemetry is completely anonymous. Thank you for participating!"
            );
        }
        false => {
            turborepo_stdio::stdoutln!(
                "\nStatus: {}",
                base.color_config.apply(BOLD_RED.apply_to("Disabled"))
            );
            turborepo_stdio::stdoutln!(
                "\nYou have opted-out of Turborepo anonymous telemetry. No data will be collected \
                 from your machine."
            );
        }
    }
    turborepo_stdio::stdoutln!("Learn more: https://turborepo.dev/docs/telemetry");
}

fn log_error(message: &str, error: &str, base: &ConfigCtx) {
    turborepo_stdio::stdoutln!(
        "{}: {}",
        color!(base.color_config, BOLD_RED, "{}", message),
        color!(base.color_config, BOLD_RED, "{}", error)
    );
}

fn configure(command: &Option<TelemetryCommand>, base: &ConfigCtx, telemetry: CommandEventBuilder) {
    let config = TelemetryConfig::with_default_config_path();
    let mut config = match config {
        Ok(config) => config,
        Err(e) => {
            log_error("Failed to load telemetry config", &e.to_string(), base);
            return;
        }
    };

    match command {
        Some(TelemetryCommand::Enable) => {
            let result = config.enable();
            match result {
                Ok(_) => {
                    turborepo_stdio::stdoutln!(
                        "{}",
                        color!(base.color_config, BOLD, "{}", "Success!")
                    );
                    log_status(config, base);
                    telemetry.track_telemetry_config(true);
                }
                Err(e) => log_error("Failed to enable telemetry", &e.to_string(), base),
            }
        }
        Some(TelemetryCommand::Disable) => {
            let result = config.disable();
            match result {
                Ok(_) => {
                    turborepo_stdio::stdoutln!(
                        "{}",
                        color!(base.color_config, BOLD, "{}", "Success!")
                    );
                    log_status(config, base);
                    telemetry.track_telemetry_config(false);
                }
                Err(e) => log_error("Failed to disable telemetry", &e.to_string(), base),
            }
        }
        _ => {
            log_status(config, base);
        }
    }
}
