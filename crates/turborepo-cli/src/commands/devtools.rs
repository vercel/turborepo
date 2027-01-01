//! `turbo devtools` command implementation.
//!
//! Starts a WebSocket server that serves package graph data
//! and watches for file changes to push updates.

use turborepo_devtools::{DevtoolsServer, find_available_port};
use turborepo_telemetry::events::command::CommandEventBuilder;

use crate::{
    cli::{Args, CliCommand, Error as CliError},
    commands::ConfigCtx,
    devtools::ProperTaskGraphBuilder,
};

const DEVTOOLS_URL: &str = if cfg!(debug_assertions) {
    "http://localhost:3000/devtools"
} else {
    "https://turborepo.dev/devtools"
};
const DEVTOOLS_ORIGIN: &str = if cfg!(debug_assertions) {
    "http://localhost:3000"
} else {
    "https://turborepo.dev"
};

/// Runs the devtools server.
pub(crate) struct Devtools {
    pub port: u16,
    pub no_open: bool,
    pub args: Args,
}

impl CliCommand for Devtools {
    type Context = ConfigCtx;
    const NAME: &'static str = "devtools";

    async fn run(self, base: ConfigCtx, _event: CommandEventBuilder) -> Result<i32, CliError> {
        let Devtools {
            port,
            no_open,
            args,
        } = self;
        let port = find_available_port(port);

        let watcher_paths = base
            .configured_root_turbo_json_path()
            .cloned()
            .into_iter()
            .collect();
        let mut task_graph_builder =
            ProperTaskGraphBuilder::new(base.repo_root.clone(), args, base.env.clone());
        task_graph_builder.activate_managed()?;

        let server = DevtoolsServer::new_with_paths(
            base.repo_root,
            port,
            task_graph_builder,
            DEVTOOLS_ORIGIN,
            watcher_paths,
        );

        let url = format!(
            "{}?port={}#token={}",
            DEVTOOLS_URL,
            port,
            server.auth_token()
        );

        turborepo_stdio::stdoutln!();
        turborepo_stdio::stdoutln!("  Turborepo Devtools");
        turborepo_stdio::stdoutln!("  ──────────────────────────────────────");
        turborepo_stdio::stdoutln!("  WebSocket: ws://localhost:{} (token required)", port);
        turborepo_stdio::stdoutln!("  Browser:   {}", url);
        turborepo_stdio::stdoutln!();
        turborepo_stdio::stdoutln!("  Press Ctrl+C to stop");
        turborepo_stdio::stdoutln!();

        if !no_open && let Err(e) = webbrowser::open(&url) {
            turborepo_stdio::stderrln!("  Warning: Could not open browser: {}", e);
        }

        server
            .run()
            .await
            .map_err(|e| CliError::Devtools(Box::new(e)))?;

        Ok(0)
    }
}
