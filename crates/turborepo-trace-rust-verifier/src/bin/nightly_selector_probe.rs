use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    env,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::Serialize;
use turbopath::AbsoluteSystemPathBuf;
use turborepo_repository::toolchain::ProbeEnv;
use turborepo_scm::SCM;
use turborepo_trace::{
    AffectedRequest, CargoTests, Changes, Framework, Packages, Repo, WhyRequest, affected,
    affected_cargo_packages, why,
};

#[derive(Debug, Serialize)]
struct NightlyWorkspaceProbeOutput {
    worktree_root: String,
    base_rev: String,
    workspace_member_count: usize,
    excluded_packages: Vec<String>,
    affected_cargo_status: String,
    affected_cargo_error: Option<String>,
    selected_packages: BTreeMap<String, String>,
    selected_features: BTreeSet<String>,
    skip_exact: BTreeSet<String>,
    harness_names_count: Option<usize>,
    source_only: bool,
    standalone_run_all: Option<bool>,
    standalone_selected_targets: Vec<StandaloneSelectedTarget>,
    standalone_error: Option<String>,
    non_file_changed_witnesses: BTreeMap<String, String>,
}

#[derive(Debug, Serialize)]
struct StandaloneSelectedTarget {
    path: String,
    package: String,
    reason: String,
    functions: Option<Vec<String>>,
}

fn parse_args() -> Result<(PathBuf, String)> {
    let mut args = env::args().skip(1);
    let mut worktree: Option<PathBuf> = None;
    let mut base = "HEAD".to_owned();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--worktree" => {
                let value = args
                    .next()
                    .ok_or_else(|| anyhow!("missing value for `--worktree`"))?;
                worktree = Some(PathBuf::from(value));
            }
            "--base" => {
                base = args
                    .next()
                    .ok_or_else(|| anyhow!("missing value for `--base`"))?;
            }
            other => return Err(anyhow!("unknown argument `{other}`")),
        }
    }

    let worktree = worktree.ok_or_else(|| anyhow!("missing required `--worktree <path>`"))?;
    Ok((worktree, base))
}

fn build_probe_env() -> ProbeEnv {
    let mut overrides = Vec::new();
    for key in [
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "CARGO_HOME",
        "RUSTFLAGS",
        "RUSTDOCFLAGS",
        "PATH",
    ] {
        if let Ok(value) = env::var(key) {
            overrides.push((key.to_owned(), value));
        }
    }
    ProbeEnv::from_managed_overrides(overrides)
}

fn matches_simple_glob(pattern: &str, text: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        text.starts_with(prefix)
    } else {
        pattern == text
    }
}

fn load_members_and_exclusions(
    root: &Path,
    probe_env: &ProbeEnv,
) -> Result<(HashMap<String, String>, Vec<String>)> {
    let out = probe_env
        .command("cargo", root)
        .current_dir(root)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .output()
        .context("failed to run `cargo metadata --no-deps --offline`")?;
    ensure!(
        out.status.success(),
        "`cargo metadata` failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let value: serde_json::Value =
        serde_json::from_slice(&out.stdout).context("invalid `cargo metadata` JSON")?;

    let member_ids: BTreeSet<&str> = value["workspace_members"]
        .as_array()
        .ok_or_else(|| anyhow!("missing `workspace_members` in `cargo metadata`"))?
        .iter()
        .filter_map(|v| v.as_str())
        .collect();

    let packages = value["packages"]
        .as_array()
        .ok_or_else(|| anyhow!("missing `packages` in `cargo metadata`"))?;

    let mut members = HashMap::new();
    let mut member_names = BTreeSet::new();
    for pkg in packages {
        let Some(id) = pkg["id"].as_str() else {
            continue;
        };
        if !member_ids.contains(id) {
            continue;
        }
        let Some(name) = pkg["name"].as_str() else {
            continue;
        };
        members.insert(id.to_owned(), name.to_owned());
        member_names.insert(name.to_owned());
    }

    let mut excluded = BTreeSet::new();
    if let Some(patterns) = value
        .pointer("/metadata/turborepo/test/exclude")
        .and_then(|v| v.as_array())
    {
        for pattern in patterns.iter().filter_map(|v| v.as_str()) {
            for name in &member_names {
                if matches_simple_glob(pattern, name) {
                    excluded.insert(name.clone());
                }
            }
        }
    }

    Ok((members, excluded.into_iter().collect()))
}

fn describe_cargo_tests(tests: &CargoTests) -> String {
    match tests {
        CargoTests::Package => "package".to_owned(),
        CargoTests::Library { doctests } => format!("library(doctests={doctests})"),
        CargoTests::Integration(names) => {
            let joined = names.iter().cloned().collect::<Vec<_>>().join(",");
            format!("integration({joined})")
        }
    }
}

fn run() -> Result<ExitCode> {
    let (worktree, base_rev) = parse_args()?;
    let canonical = worktree
        .canonicalize()
        .with_context(|| format!("failed to canonicalize `{}`", worktree.display()))?;
    let abs = AbsoluteSystemPathBuf::try_from(canonical.as_path())
        .context("failed to convert worktree path to AbsoluteSystemPathBuf")?;
    let probe_env = build_probe_env();

    let (members, excluded) = load_members_and_exclusions(&canonical, &probe_env)?;

    let scm = SCM::new(&abs);
    let packages = Packages::default();
    let turbo_json = abs.join_component("turbo.json");
    let cache_dir = abs.join_components(&[".turbo", "cache"]);
    let repo = Repo {
        root: &abs,
        cwd: &abs,
        packages: &packages,
        scm: &scm,
        root_turbo_json: &turbo_json,
        cache_dir: &cache_dir,
    };

    let (
        affected_cargo_status,
        affected_cargo_error,
        selected_packages,
        selected_features,
        skip_exact,
        harness_names_count,
        source_only,
    ) = match affected_cargo_packages(
        &repo,
        &members,
        &excluded,
        Some(base_rev.clone()),
        None,
        &probe_env,
    ) {
        Ok(Some(selection)) => {
            let pkgs = selection
                .packages
                .iter()
                .map(|(k, v)| (k.clone(), describe_cargo_tests(v)))
                .collect();
            (
                "selected".to_owned(),
                None,
                pkgs,
                selection.features,
                selection.skip_exact,
                selection.harness_names.map(|names| names.len()),
                selection.source_only,
            )
        }
        Ok(None) => (
            "fail-open-none".to_owned(),
            None,
            BTreeMap::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            None,
            false,
        ),
        Err(err) => (
            "error".to_owned(),
            Some(err.to_string()),
            BTreeMap::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            None,
            false,
        ),
    };

    let (standalone_run_all, standalone_selected_targets, standalone_error) = match affected(
        &repo,
        &AffectedRequest {
            changes: Changes::Scm {
                base: Some(base_rev.clone()),
                head: None,
            },
            tests: vec![Framework::CargoTest],
            strict: false,
            packages: None,
        },
    ) {
        Ok(result) => {
            let targets = result
                .items
                .into_iter()
                .map(|item| StandaloneSelectedTarget {
                    path: item.path,
                    package: item.package,
                    reason: format!("{:?}", item.reason),
                    functions: item.functions,
                })
                .collect();
            (Some(result.run_all), targets, None)
        }
        Err(err) => (None, Vec::new(), Some(err.to_string())),
    };

    let mut non_file_changed_witnesses = BTreeMap::new();
    for target in &standalone_selected_targets {
        if !target.reason.starts_with("FileChanged") && !target.reason.starts_with("TestChanged") {
            let mut buf = Vec::new();
            let req = WhyRequest {
                test: Some(target.path.clone()),
                file: None,
                affected: AffectedRequest {
                    changes: Changes::Scm {
                        base: Some(base_rev.clone()),
                        head: None,
                    },
                    tests: vec![Framework::CargoTest],
                    strict: false,
                    packages: None,
                },
                summary: false,
                top: 0,
                json: false,
            };
            match why(&repo, &req, &mut buf) {
                Ok(_) => {
                    non_file_changed_witnesses.insert(
                        target.path.clone(),
                        String::from_utf8_lossy(&buf).trim().to_owned(),
                    );
                }
                Err(err) => {
                    non_file_changed_witnesses
                        .insert(target.path.clone(), format!("why error: {err}"));
                }
            }
        }
    }

    let output = NightlyWorkspaceProbeOutput {
        worktree_root: canonical.display().to_string(),
        base_rev,
        workspace_member_count: members.len(),
        excluded_packages: excluded,
        affected_cargo_status,
        affected_cargo_error,
        selected_packages,
        selected_features,
        skip_exact,
        harness_names_count,
        source_only,
        standalone_run_all,
        standalone_selected_targets,
        standalone_error,
        non_file_changed_witnesses,
    };

    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, &output)?;
    writeln!(stdout)?;
    Ok(ExitCode::SUCCESS)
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
