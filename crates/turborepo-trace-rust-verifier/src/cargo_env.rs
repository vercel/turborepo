use std::{
    path::Path,
    process::{Command, Output},
};

use anyhow::{Context, Result, ensure};

use crate::model::ToolchainProvenance;

/// Stable baseline environment applied to every Cargo subprocess spawned by the
/// verifier so workspace nightly flags in `.cargo/config.toml` and
/// `rust-toolchain.toml` never leak into stable baseline verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StableCargoEnv {
    pub toolchain: String,
    pub rustflags: String,
    pub rustdocflags: String,
}

impl Default for StableCargoEnv {
    fn default() -> Self {
        Self {
            toolchain: "stable".to_owned(),
            rustflags: String::new(),
            rustdocflags: String::new(),
        }
    }
}

impl StableCargoEnv {
    pub fn with_toolchain(toolchain: impl Into<String>) -> Self {
        Self {
            toolchain: toolchain.into(),
            rustflags: String::new(),
            rustdocflags: String::new(),
        }
    }

    pub fn cargo_command(&self, workspace_root: &Path) -> Command {
        let mut cmd = Command::new("cargo");
        cmd.current_dir(workspace_root);
        self.apply(&mut cmd);
        cmd
    }

    pub fn rustc_command(&self, workspace_root: &Path) -> Command {
        let mut cmd = Command::new("rustc");
        cmd.current_dir(workspace_root);
        self.apply(&mut cmd);
        cmd
    }

    pub fn apply(&self, cmd: &mut Command) {
        cmd.env("RUSTUP_TOOLCHAIN", &self.toolchain)
            .env("RUSTFLAGS", &self.rustflags)
            .env("RUSTDOCFLAGS", &self.rustdocflags);
    }

    pub fn probe_provenance(&self, workspace_root: &Path) -> Result<ToolchainProvenance> {
        let rustc_out = self
            .rustc_command(workspace_root)
            .arg("--version")
            .output()
            .context("failed to run `rustc --version`")?;
        ensure!(
            rustc_out.status.success(),
            "`rustc --version` failed: {}",
            String::from_utf8_lossy(&rustc_out.stderr).trim()
        );

        let cargo_out = self
            .cargo_command(workspace_root)
            .arg("--version")
            .output()
            .context("failed to run `cargo --version`")?;
        ensure!(
            cargo_out.status.success(),
            "`cargo --version` failed: {}",
            String::from_utf8_lossy(&cargo_out.stderr).trim()
        );

        Ok(ToolchainProvenance {
            rustup_toolchain: self.toolchain.clone(),
            rustc_version: String::from_utf8_lossy(&rustc_out.stdout)
                .trim()
                .to_owned(),
            cargo_version: String::from_utf8_lossy(&cargo_out.stdout)
                .trim()
                .to_owned(),
            rustflags: self.rustflags.clone(),
            rustdocflags: self.rustdocflags.clone(),
        })
    }
}

pub fn ensure_success(output: &Output, label: &str) -> Result<()> {
    ensure!(
        output.status.success(),
        "{label} exited with {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

pub fn git_head_commit(repo_root: &Path) -> Result<String> {
    let output = Command::new("git")
        .current_dir(repo_root)
        .args(["rev-parse", "HEAD"])
        .output()
        .context("failed to run `git rev-parse HEAD`")?;
    ensure_success(&output, "git rev-parse HEAD")?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
