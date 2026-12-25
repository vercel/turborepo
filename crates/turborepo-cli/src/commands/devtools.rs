//! `turbo devtools` command implementation.
//!
//! Starts a WebSocket server that serves package graph data
//! and watches for file changes to push updates.

use turbopath::AbsoluteSystemPathBuf;
use turborepo_devtools::{DevtoolsServer, find_available_port};

use crate::{
    Args,
    cli::{self, resolve_configuration_from_args},
    devtools::ProperTaskGraphBuilder,
};

// In production, use the hosted devtools UI
// For local development, set TURBO_DEVTOOLS_LOCAL=1 to use localhost:3000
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

/// Run the devtools server.
pub async fn run(
    repo_root: AbsoluteSystemPathBuf,
    args: Args,
    port: u16,
    no_open: bool,
    env: &crate::Env,
) -> Result<(), cli::Error> {
    // Find available port
    let port = find_available_port(port);

    // Create the task graph builder that uses EngineBuilder
    // This ensures the devtools shows the same task graph as `turbo run`
    // Only snapshot an explicit path. Default turbo.json/turbo.jsonc selection
    // remains refreshable through the normal filename watches.
    let config = resolve_configuration_from_args(&repo_root, &args, env)?;
    let watcher_paths = config
        .configured_root_turbo_json_path()
        .cloned()
        .into_iter()
        .collect();
    let mut task_graph_builder = ProperTaskGraphBuilder::new(repo_root.clone(), args, env.clone());
    task_graph_builder.activate_managed()?;

    // Create server with the task graph builder
    let server = DevtoolsServer::new_with_paths(
        repo_root,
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

    // Open browser
    if !no_open && let Err(e) = webbrowser::open(&url) {
        turborepo_stdio::stderrln!("  Warning: Could not open browser: {}", e);
    }

    // Run server
    server
        .run()
        .await
        .map_err(|e| cli::Error::Devtools(Box::new(e)))?;

    Ok(())
}
