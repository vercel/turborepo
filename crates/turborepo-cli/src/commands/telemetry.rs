use turborepo_style::{BOLD, BOLD_GREEN, BOLD_RED, color};
use turborepo_telemetry::{config::TelemetryConfig, events::command::CommandEventBuilder};

use super::CommandBase;
use crate::cli::TelemetryCommand;

fn log_status(config: TelemetryConfig, base: &CommandBase) {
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

fn log_error(message: &str, error: &str, base: &CommandBase) {
    turborepo_stdio::stdoutln!(
        "{}: {}",
        color!(base.color_config, BOLD_RED, "{}", message),
        color!(base.color_config, BOLD_RED, "{}", error)
    );
}

pub fn configure(
    command: &Option<TelemetryCommand>,
    base: &mut CommandBase,
    telemetry: CommandEventBuilder,
) {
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
