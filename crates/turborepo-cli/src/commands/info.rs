use std::{
    io::{self, IsTerminal},
    path::Path,
    process,
};

use sysinfo::{RefreshKind, System, SystemExt};
use turborepo_daemon::{DaemonConnector, DaemonConnectorError};
use turborepo_repository::{
    bootstrap::javascript::{JavaScriptWorkspace, PackageManagerFallback},
    package_json::PackageJson,
    repo_files::RepoFiles,
};
use turborepo_telemetry::events::command::CommandEventBuilder;

use super::ConfigCtx;
use crate::cli::{CliCommand, Error as CliError};

// https://superuser.com/questions/1749781/how-can-i-check-if-the-environment-is-wsl-from-a-shell-script/1749811#1749811
fn is_wsl() -> bool {
    Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists()
}

/// Prints debugging information about the current environment.
pub(crate) struct Info;

impl CliCommand for Info {
    type Context = ConfigCtx;
    const NAME: &'static str = "info";

    async fn run(self, base: ConfigCtx, event: CommandEventBuilder) -> Result<i32, CliError> {
        event.track_ui_mode(base.ui_mode());
        run(base).await;
        Ok(0)
    }
}

async fn run(base: ConfigCtx) {
    // Only available memory is reported. Refreshing everything would also
    // enumerate every process, disk, network interface, and sensor.
    let system = System::new_with_specifics(RefreshKind::new().with_memory());
    let daemon_status = match DaemonConnector::new(false, false, &base.repo_root, None) {
        Ok(connector) => match connector.connect().await {
            Ok(_status) => "Running",
            Err(DaemonConnectorError::NotRunning) => "Not running",
            Err(_e) => "Error getting status",
        },
        Err(_e) => "Error getting status",
    };
    let package_manager = PackageJson::load(&base.repo_root.join_component("package.json"))
        .ok()
        .and_then(|package_json| {
            JavaScriptWorkspace::resolve(
                &base.repo_root,
                &package_json,
                &RepoFiles::new(),
                PackageManagerFallback::InvalidDeclaration,
            )
            .ok()
            .map(|resolved| resolved.package_manager_display())
        })
        .unwrap_or_else(|| "Not found".to_owned());

    turborepo_stdio::stdoutln!("CLI:");
    turborepo_stdio::stdoutln!("   Version: {}", base.version);

    let exe_path = std::env::current_exe().map_or_else(
        |e| format!("Cannot determine current binary: {e}").to_owned(),
        |path| path.to_string_lossy().into_owned(),
    );

    turborepo_stdio::stdoutln!("   Path to executable: {exe_path}");
    turborepo_stdio::stdoutln!("   Daemon status: {daemon_status}");
    turborepo_stdio::stdoutln!("   Package manager: {package_manager}");
    turborepo_stdio::stdoutln!();

    turborepo_stdio::stdoutln!("Platform:");
    turborepo_stdio::stdoutln!("   Architecture: {}", std::env::consts::ARCH);
    turborepo_stdio::stdoutln!("   Operating system: {}", std::env::consts::OS);
    turborepo_stdio::stdoutln!("   WSL: {}", is_wsl());
    turborepo_stdio::stdoutln!(
        "   Available memory (MB): {}",
        system.available_memory() / 1024 / 1024
    );
    turborepo_stdio::stdoutln!(
        "   Available CPU cores: {}",
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    );
    turborepo_stdio::stdoutln!();

    let node_version = process::Command::new("node")
        .arg("--version")
        .output()
        .ok()
        .and_then(|output| {
            output
                .status
                .success()
                .then(|| String::from_utf8(output.stdout).ok())
                .flatten()
                .map(|v| v.trim().to_owned())
        })
        .unwrap_or_else(|| "Not found".to_owned());

    turborepo_stdio::stdoutln!("Environment:");
    turborepo_stdio::stdoutln!("   CI: {:#?}", turborepo_ci::Vendor::get_name());
    turborepo_stdio::stdoutln!(
        "   AI agent: {}",
        turborepo_ai_agents::get_agent().unwrap_or("None")
    );
    turborepo_stdio::stdoutln!(
        "   Terminal (TERM): {}",
        base.env.term().unwrap_or("unknown")
    );

    turborepo_stdio::stdoutln!(
        "   Terminal program (TERM_PROGRAM): {}",
        base.env.term_program().unwrap_or("unknown")
    );
    turborepo_stdio::stdoutln!(
        "   Terminal program version (TERM_PROGRAM_VERSION): {}",
        base.env.term_program_version().unwrap_or("unknown")
    );
    turborepo_stdio::stdoutln!(
        "   Shell (SHELL): {}",
        base.env.shell().unwrap_or("unknown")
    );
    turborepo_stdio::stdoutln!("   stdin: {}", io::stdin().is_terminal());
    turborepo_stdio::stdoutln!("   Node.js version: {node_version}");
    turborepo_stdio::stdoutln!();
}
