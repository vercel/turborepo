#![allow(clippy::unwrap_used)]
// `turborepo-lsp daemon start` spawns a detached daemon whose stdio inheritance
// hangs `Command::output()` on Windows.
#![cfg(unix)]

use std::{
    path::{Path, PathBuf},
    process::Command,
};

fn lsp_binary() -> PathBuf {
    if let Some(path) = option_env!("CARGO_BIN_EXE_turborepo-lsp") {
        return PathBuf::from(path);
    }
    // Cargo sets `CARGO_BIN_EXE_turborepo-lsp` at compile time, but on Linux
    // `/bin/sh` (dash) in a managed `rustc` wrapper strips env vars whose names
    // contain hyphens. Cargo places the built package binary next to the
    // integration test's `deps/` directory.
    let exe = std::env::current_exe().unwrap();
    let dir = exe
        .parent()
        .and_then(|deps| {
            if deps.file_name().is_some_and(|name| name == "deps") {
                deps.parent()
            } else {
                Some(deps)
            }
        })
        .unwrap();
    dir.join(format!("turborepo-lsp{}", std::env::consts::EXE_SUFFIX))
}

fn run_daemon(repo_root: &Path, args: &[&str]) -> std::process::Output {
    Command::new(lsp_binary())
        .current_dir(repo_root)
        .arg("daemon")
        .args(args)
        .output()
        .unwrap()
}

struct StopOnDrop<'a>(&'a Path);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        let _ = run_daemon(self.0, &["stop"]);
    }
}

#[test]
fn manages_daemon_lifecycle() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(
        repo.path().join("package.json"),
        r#"{"name":"daemon-lifecycle-test","packageManager":"pnpm@10.28.0"}"#,
    )
    .unwrap();
    let _stop_on_drop = StopOnDrop(repo.path());

    let start = run_daemon(repo.path(), &["start"]);
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&start.stdout),
        "✓ daemon is running\n"
    );

    let status = run_daemon(repo.path(), &["status", "--json"]);
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert!(status["uptime_ms"].is_u64());
    assert!(status["pid_file"].is_string());
    assert!(status["sock_file"].is_string());
    assert!(Path::new(status["log_file"].as_str().unwrap()).exists());

    let restart = run_daemon(repo.path(), &["restart"]);
    assert!(
        restart.status.success(),
        "{}",
        String::from_utf8_lossy(&restart.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&restart.stdout),
        "✓ restarted daemon\n"
    );

    let stop = run_daemon(repo.path(), &["stop"]);
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&stop.stdout), "✓ stopped daemon\n");

    let clean = run_daemon(repo.path(), &["clean"]);
    assert!(
        clean.status.success(),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&clean.stdout), "Done\n");
}
