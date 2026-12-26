// Bump all rust changes
#![deny(clippy::all)]

use std::{
    ffi::{OsStr, OsString},
    future::Future,
    pin::Pin,
    sync::Arc,
};

use anyhow::{Context, Result};
use miette::Report;
use turborepo_cli::Invocation;

const INTERNAL_LSP_COMMAND: &str = "__internal_lsp";
#[cfg(windows)]
const INTERNAL_WINDOWS_CTRL_C_COMMAND: &str = "__internal_windows_ctrl_c";

#[cfg(feature = "heap-dhat")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

#[cfg(all(not(feature = "heap-dhat"), not(target_os = "windows")))]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Debug, PartialEq)]
enum InternalLspCommand {
    Probe,
    Server,
}

#[cfg(windows)]
enum InternalWindowsConsoleCommand {
    CtrlC(u32),
}

/// Concrete [`turborepo_query_api::QueryServer`] that delegates to
/// `turborepo_query`.
///
/// Lives in the binary crate because it's the only place that depends on both
/// `turborepo-cli` and `turborepo-query`, enabling the dependency inversion
/// that allows them to compile in parallel.
struct TurboQueryServer;

impl turborepo_query_api::QueryServer for TurboQueryServer {
    fn execute_query<'a>(
        &'a self,
        run: Arc<dyn turborepo_query_api::QueryRun>,
        query: &'a str,
        variables_json: Option<&'a str>,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<turborepo_query_api::QueryResult, turborepo_query_api::Error>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move { turborepo_query::execute_query(run, query, variables_json).await })
    }

    fn run_query_server(
        &self,
        run: Arc<dyn turborepo_query_api::QueryRun>,
        signal: turborepo_signals::SignalHandler,
    ) -> Pin<Box<dyn Future<Output = Result<(), turborepo_query_api::Error>> + Send + '_>> {
        Box::pin(async move { turborepo_query::run_query_server(run, signal).await })
    }

    fn affected_packages(
        &self,
        run: Arc<dyn turborepo_query_api::QueryRun>,
        request: turborepo_query_api::AffectedQueryRequest,
    ) -> Result<turborepo_query_api::QueryResult, turborepo_query_api::Error> {
        turborepo_query::execute_affected_packages(run, request)
    }

    fn affected_tasks(
        &self,
        run: Arc<dyn turborepo_query_api::QueryRun>,
        request: turborepo_query_api::AffectedQueryRequest,
    ) -> Result<turborepo_query_api::QueryResult, turborepo_query_api::Error> {
        turborepo_query::execute_affected_tasks(run, request)
    }

    fn list_packages(
        &self,
        run: Arc<dyn turborepo_query_api::QueryRun>,
    ) -> Result<Vec<turborepo_query_api::QueryPackage>, turborepo_query_api::Error> {
        turborepo_query::list_packages(run)
    }

    fn package_details(
        &self,
        run: Arc<dyn turborepo_query_api::QueryRun>,
        packages: Vec<String>,
    ) -> Result<Vec<turborepo_query_api::QueryPackageDetail>, turborepo_query_api::Error> {
        turborepo_query::package_details(run, packages)
    }
}

// This function should not expanded. Please add any logic to
// `turborepo_cli::main` instead
fn main() -> Result<()> {
    let args: Vec<OsString> = std::env::args_os().collect();
    let invocation = Invocation::scan(&args);

    #[cfg(windows)]
    if let Some(command) = internal_windows_ctrl_c_command(&invocation) {
        let exit_code = match command {
            InternalWindowsConsoleCommand::CtrlC(pid) => send_windows_ctrl_c(pid),
        };
        std::process::exit(exit_code);
    }

    if let Some(command) = internal_lsp_command(&invocation) {
        if command == InternalLspCommand::Probe {
            turborepo_stdio::stdoutln!("turbo-lsp");
            return Ok(());
        }

        turborepo_lsp::run_lsp_server();
        return Ok(());
    }

    std::panic::set_hook(Box::new(turborepo_cli::panic_handler));

    let query_server: Arc<dyn turborepo_cli::QueryServer> = Arc::new(TurboQueryServer);
    let worker = std::thread::Builder::new()
        .name("turbo".into())
        .stack_size(32 * 1024 * 1024)
        .spawn(move || {
            let invocation = Invocation::scan(&args);
            turborepo_cli::main(Some(query_server), invocation).unwrap_or_else(|err| {
                turborepo_stdio::stderrln!("{:?}", Report::new(err));
                1
            })
        })
        .context("failed to spawn turbo worker")?;
    let exit_code = worker
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));

    turborepo_cli::finish_heap_profile();
    turborepo_cli::process_exit::exit(exit_code)
}

#[cfg(windows)]
fn attach_to_windows_console(pid: u32) -> bool {
    use windows_sys::Win32::System::Console::{AttachConsole, FreeConsole};

    unsafe { FreeConsole() };
    (unsafe { AttachConsole(pid) }) != 0
}

#[cfg(windows)]
fn send_windows_ctrl_c(pid: u32) -> i32 {
    use windows_sys::Win32::{
        Foundation::TRUE,
        System::Console::{
            CTRL_C_EVENT, FreeConsole, GenerateConsoleCtrlEvent, SetConsoleCtrlHandler,
        },
    };

    if !attach_to_windows_console(pid) {
        return 1;
    }

    unsafe {
        SetConsoleCtrlHandler(None, TRUE);
    }
    let success = unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) } != 0;
    std::thread::sleep(std::time::Duration::from_millis(100));
    unsafe { FreeConsole() };

    if success { 0 } else { 1 }
}

#[cfg(windows)]
fn internal_windows_ctrl_c_command(
    invocation: &Invocation<'_>,
) -> Option<InternalWindowsConsoleCommand> {
    let mut words = invocation.default_command_words().iter();
    if words.next()?.as_os_str() != OsStr::new(INTERNAL_WINDOWS_CTRL_C_COMMAND) {
        return None;
    }

    let subcommand_or_pid = words.next()?;
    if subcommand_or_pid.as_os_str() == OsStr::new("ctrl_c") {
        let pid = words.next()?.to_str()?.parse().ok()?;
        Some(InternalWindowsConsoleCommand::CtrlC(pid))
    } else {
        let pid = subcommand_or_pid.to_str()?.parse().ok()?;
        Some(InternalWindowsConsoleCommand::CtrlC(pid))
    }
}

fn internal_lsp_command(invocation: &Invocation<'_>) -> Option<InternalLspCommand> {
    let mut words = invocation.default_command_words().iter();
    if words.next()?.as_os_str() != OsStr::new(INTERNAL_LSP_COMMAND) {
        return None;
    }

    if words
        .next()
        .is_some_and(|word| word.as_os_str() == OsStr::new("--probe"))
    {
        Some(InternalLspCommand::Probe)
    } else {
        Some(InternalLspCommand::Server)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use turborepo_cli::Invocation;

    use super::{InternalLspCommand, internal_lsp_command};

    fn lsp(args: &[&str]) -> Option<InternalLspCommand> {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        internal_lsp_command(&Invocation::scan(&args))
    }

    #[test]
    fn detects_internal_lsp_probe() {
        assert_eq!(
            lsp(&["turbo", "__internal_lsp", "--probe"]),
            Some(InternalLspCommand::Probe)
        );
    }

    #[test]
    fn detects_shimmed_internal_lsp_probe() {
        assert_eq!(
            lsp(&["turbo", "--skip-infer", "__internal_lsp", "--probe", "--",]),
            Some(InternalLspCommand::Probe)
        );
    }

    #[test]
    fn detects_internal_lsp_server() {
        assert_eq!(
            lsp(&["turbo", "--skip-infer", "__internal_lsp", "--"]),
            Some(InternalLspCommand::Server)
        );
    }

    #[test]
    fn detects_internal_lsp_after_shared_global_flags() {
        // The scan reads globals from the same grammar, so a stripped legacy
        // flag or a global flag before the helper command does not hide it.
        for args in [
            vec!["turbo", "--single-package", "__internal_lsp", "--probe"],
            vec![
                "turbo",
                "--cwd",
                "repo",
                "--skip-infer",
                "__internal_lsp",
                "--probe",
            ],
        ] {
            assert_eq!(lsp(&args), Some(InternalLspCommand::Probe), "{args:?}");
        }
    }

    #[test]
    fn ignores_regular_turbo_command() {
        assert_eq!(lsp(&["turbo", "run", "build"]), None);
        assert_eq!(lsp(&["turbo", "run", "__internal_lsp"]), None);
        assert_eq!(lsp(&["turbo", "--", "__internal_lsp"]), None);
    }

    #[cfg(unix)]
    #[test]
    fn ignores_non_utf8_arguments() {
        use std::os::unix::ffi::OsStringExt;

        let args = vec![
            OsString::from("turbo"),
            OsString::from_vec(b"run-\xFF".to_vec()),
        ];
        assert_eq!(internal_lsp_command(&Invocation::scan(&args)), None);
    }
}
