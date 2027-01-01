use std::{
    env,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result, anyhow};
use turborepo_trace_rust_verifier::{
    DEFAULT_PINNED_CRATE,
    cargo_env::StableCargoEnv,
    contract::{ScoreState, run_contract_self_check},
    model::RequiredRepo,
    reconcile_workspace_package, run_verify,
    single_binary::run_turborepo_spanned_single_binary_replay,
    toolchain_compare::run_stable_vs_nightly_spanned_replay,
};

enum CommandMode {
    Verify {
        workspace_root: PathBuf,
        package: String,
    },
    Inventory {
        workspace_root: PathBuf,
        package: String,
    },
    SingleBinary {
        workspace_root: PathBuf,
    },
    ToolchainCompare {
        workspace_root: PathBuf,
    },
    Contract,
}

fn parse_args() -> Result<CommandMode> {
    let mut args = env::args().skip(1);
    let subcommand = args.next().unwrap_or_else(|| "verify".to_owned());

    let mut workspace_root: Option<PathBuf> = None;
    let mut package = DEFAULT_PINNED_CRATE.to_owned();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workspace-root" => {
                let value = args
                    .next()
                    .ok_or_else(|| anyhow!("missing value for `--workspace-root`"))?;
                workspace_root = Some(PathBuf::from(value));
            }
            "--package" | "-p" => {
                package = args
                    .next()
                    .ok_or_else(|| anyhow!("missing value for `{arg}`"))?;
            }
            other => {
                return Err(anyhow!(
                    "unknown argument `{other}` (expected `verify`, `inventory`, `single-binary`, `toolchain-compare`, or `contract`)"
                ));
            }
        }
    }

    let root = match workspace_root {
        Some(path) => path,
        None => default_workspace_root()?,
    };

    match subcommand.as_str() {
        "verify" => Ok(CommandMode::Verify {
            workspace_root: root,
            package,
        }),
        "inventory" => Ok(CommandMode::Inventory {
            workspace_root: root,
            package,
        }),
        "single-binary" => Ok(CommandMode::SingleBinary {
            workspace_root: root,
        }),
        "toolchain-compare" => Ok(CommandMode::ToolchainCompare {
            workspace_root: root,
        }),
        "contract" => Ok(CommandMode::Contract),
        other => Err(anyhow!(
            "unknown subcommand `{other}` (expected `verify`, `inventory`, `single-binary`, `toolchain-compare`, or `contract`)"
        )),
    }
}

fn default_workspace_root() -> Result<PathBuf> {
    let cwd = env::current_dir().context("failed to read current working directory")?;
    if cwd.join("Cargo.toml").is_file() {
        return Ok(cwd);
    }
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| anyhow!("failed to infer workspace root from CARGO_MANIFEST_DIR"))
}

fn write_json<T: serde::Serialize>(value: &T) -> Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, value)?;
    writeln!(stdout)?;
    Ok(())
}

fn run() -> Result<ExitCode> {
    match parse_args()? {
        CommandMode::Contract => {
            run_contract_self_check().map_err(|msg| anyhow!("contract self-check failed: {msg}"))?;
            let mut stdout = io::stdout().lock();
            writeln!(stdout, "contract self-check: OK")?;
            Ok(ExitCode::SUCCESS)
        }
        CommandMode::Inventory {
            workspace_root,
            package,
        } => {
            let env = StableCargoEnv::default();
            let (report, _) = reconcile_workspace_package(
                &workspace_root,
                RequiredRepo::Turborepo.slug(),
                &package,
                &env,
            )?;
            write_json(&report)?;
            if report.is_clean() {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::from(2))
            }
        }
        CommandMode::SingleBinary { workspace_root } => {
            let env = StableCargoEnv::default();
            let report = run_turborepo_spanned_single_binary_replay(&workspace_root, &env)?;
            write_json(&report)?;
            if report.comparison.misses.is_empty()
                && report.comparison.prediction_execution_mismatches.is_empty()
            {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::from(2))
            }
        }
        CommandMode::ToolchainCompare { workspace_root } => {
            let env = StableCargoEnv::default();
            let report = run_stable_vs_nightly_spanned_replay(&workspace_root, &env)?;
            write_json(&report)?;
            let nightly_ok = report.nightly_arm.as_ref().is_some_and(|arm| {
                arm.comparison.misses.is_empty()
                    && arm.comparison.prediction_execution_mismatches.is_empty()
            });
            if report.stable_arm.comparison.misses.is_empty()
                && report
                    .stable_arm
                    .comparison
                    .prediction_execution_mismatches
                    .is_empty()
                && nightly_ok
            {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::from(2))
            }
        }
        CommandMode::Verify {
            workspace_root,
            package,
        } => {
            let report = run_verify(&workspace_root, &package)?;
            write_json(&report)?;
            match report.score_state {
                ScoreState::Scored(_) => Ok(ExitCode::SUCCESS),
                ScoreState::Unscored { .. } => Ok(ExitCode::from(2)),
            }
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "error: {err:#}");
            ExitCode::FAILURE
        }
    }
}
