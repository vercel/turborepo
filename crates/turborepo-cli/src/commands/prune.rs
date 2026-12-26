pub(crate) use turborepo_prune::{DEFAULT_OUTPUT_DIR, Error};
use turborepo_telemetry::events::{EventBuilder, command::CommandEventBuilder};

use super::RunCtx;
use crate::cli::{CliCommand, Error as CliError};

/// Prepares a subset of the monorepo for deployment.
pub(crate) struct Prune {
    pub scope: Vec<String>,
    pub docker: bool,
    pub production: bool,
    pub output_dir: String,
    pub use_gitignore: bool,
}

impl CliCommand for Prune {
    type Context = RunCtx;
    const NAME: &'static str = "prune";

    async fn run(self, base: RunCtx, event: CommandEventBuilder) -> Result<i32, CliError> {
        event.track_ui_mode(base.ui_mode());
        let event_child = event.child();
        prune(
            &base,
            &self.scope,
            self.docker,
            self.production,
            &self.output_dir,
            self.use_gitignore,
            event_child,
        )
        .await?;
        Ok(0)
    }
}

pub(crate) async fn prune(
    base: &RunCtx,
    scope: &[String],
    docker: bool,
    production: bool,
    output_dir: &str,
    use_gitignore: bool,
    telemetry: CommandEventBuilder,
) -> Result<(), Error> {
    let input = turborepo_prune::PruneInput {
        repo_root: base.repo_root.clone(),
        color_config: base.color_config,
        scope: scope.to_vec(),
        docker,
        production,
        output_dir: output_dir.to_owned(),
        use_gitignore,
        allow_missing_package_manager: base.opts().repo_opts.allow_no_package_manager,
        future_flags: base.opts().future_flags,
        root_turbo_json_path: base.opts().repo_opts.root_turbo_json_path.clone(),
        root_config: base.root_config().cloned(),
    };

    turborepo_prune::prune(input, telemetry).await
}
