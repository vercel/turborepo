use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use turborepo_testkit::{
    GitSetup, TestRepo, corepack_dir_for_test_dir, git_commit_staged_if_changed,
};

fn sibling_corepack_path(root: &Path) -> Result<PathBuf> {
    let name = root
        .file_name()
        .and_then(|n| n.to_str())
        .context("repo root has UTF-8 file name")?;
    Ok(root.with_file_name(format!("{name}-corepack")))
}

fn assert_independent_corepack_home(value: &str) {
    let path = Path::new(value);
    assert_eq!(
        path.parent(),
        Some(std::env::temp_dir().as_path()),
        "COREPACK_HOME should live directly under temp_dir: {value}"
    );
    let suffix = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("turborepo-test-corepack-"))
        .unwrap_or_else(|| panic!("unexpected COREPACK_HOME filename: {value}"));
    assert!(
        !suffix.is_empty()
            && suffix
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "expected lowercase hex hash suffix on COREPACK_HOME: {value}"
    );
}

fn commit_subjects(repo: &TestRepo) -> Result<Vec<String>> {
    let output = repo.git(&["log", "--format=%s"])?;
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(ToOwned::to_owned)
        .collect())
}

#[test]
fn from_fixture_copies_files_initializes_git_and_isolates_config_dir() -> Result<()> {
    let repo = TestRepo::from_fixture("basic_monorepo")?;

    assert!(repo.root().join("package.json").is_file());
    assert!(repo.root().join("turbo.json").is_file());
    assert!(repo.root().join(".git").is_dir());
    assert_eq!(
        fs::read_to_string(repo.root().join(".npmrc"))?,
        "script-shell=bash\nupdate-notifier=false\n"
    );
    assert!(repo.config_dir().is_dir());
    assert!(!repo.config_dir().starts_with(repo.root()));

    let branch = String::from_utf8_lossy(&repo.git(&["branch", "--show-current"])?.stdout)
        .trim()
        .to_string();
    assert_eq!(branch, "main");
    assert_eq!(commit_subjects(&repo)?, vec!["Initial"]);
    assert!(repo.git(&["status", "--porcelain"])?.stdout.is_empty());

    Ok(())
}

fn collect_source_text(dir: &Path, out: &mut String) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if matches!(
                name.as_ref(),
                ".git" | "node_modules" | "target" | "fixtures"
            ) {
                continue;
            }
            collect_source_text(&path, out)?;
            continue;
        }
        if matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("rs" | "mjs" | "js" | "cjs" | "ts" | "tsx" | "json" | "toml" | "yml" | "yaml")
        ) {
            out.push_str(&fs::read_to_string(&path).unwrap_or_default());
            out.push('\n');
        }
    }
    Ok(())
}

#[test]
fn every_integration_fixture_is_referenced() -> Result<()> {
    let root = turborepo_testkit::workspace_root()?;
    let fixtures = root.join("turborepo-tests/integration/fixtures");
    let mut source = String::new();
    for entry in ["crates", "scripts", "packages"] {
        let dir = root.join(entry);
        if dir.is_dir() {
            collect_source_text(&dir, &mut source)?;
        }
    }
    for file in ["turbo.json", "package.json"] {
        if let Ok(text) = fs::read_to_string(root.join(file)) {
            source.push_str(&text);
            source.push('\n');
        }
    }

    let mut unreferenced = BTreeSet::new();
    for entry in fs::read_dir(&fixtures)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !source.contains(&name) {
            unreferenced.insert(name);
        }
    }
    assert!(
        unreferenced.is_empty(),
        "fixtures in turborepo-tests/integration/fixtures are not referenced anywhere: \
         {unreferenced:?}"
    );
    Ok(())
}

#[test]
fn from_fixture_errors_for_missing_fixture() {
    let err = TestRepo::from_fixture("nonexistent_fixture_that_does_not_exist");
    assert!(err.is_err());
}

#[test]
fn builder_creates_synthetic_files_without_fixture() -> Result<()> {
    let repo = TestRepo::builder()
        .file("package.json", r#"{"name":"synthetic"}"#)
        .file("apps/web/index.js", "console.log('hi');\n")
        .build()?;

    assert_eq!(
        fs::read_to_string(repo.root().join("package.json"))?,
        r#"{"name":"synthetic"}"#
    );
    assert_eq!(
        fs::read_to_string(repo.root().join("apps/web/index.js"))?,
        "console.log('hi');\n"
    );
    assert!(repo.root().join(".npmrc").is_file());
    assert_eq!(commit_subjects(&repo)?, vec!["Initial"]);
    assert!(repo.git(&["status", "--porcelain"])?.stdout.is_empty());

    Ok(())
}

#[test]
fn builder_overlays_files_and_sets_package_manager_on_fixture() -> Result<()> {
    let repo = TestRepo::builder()
        .fixture("basic_monorepo")
        .file("custom/overlay.txt", "overlaid\n")
        .package_manager("pnpm@9.0.0")
        .build()?;

    assert!(repo.root().join("turbo.json").is_file());
    assert_eq!(
        fs::read_to_string(repo.root().join("custom/overlay.txt"))?,
        "overlaid\n"
    );
    let pkg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(repo.root().join("package.json"))?)?;
    assert_eq!(pkg["packageManager"], "pnpm@9.0.0");
    assert_eq!(
        commit_subjects(&repo)?,
        vec!["Updated package manager to pnpm@9.0.0", "Initial"]
    );
    assert!(repo.git(&["status", "--porcelain"])?.stdout.is_empty());

    Ok(())
}

#[test]
fn builder_respects_git_setup_modes() -> Result<()> {
    let minimal_empty = TestRepo::builder().git(GitSetup::Minimal).build()?;
    assert!(minimal_empty.root().join(".git").is_dir());
    assert!(!minimal_empty.root().join(".npmrc").exists());
    assert_eq!(commit_subjects(&minimal_empty)?, vec!["Initial"]);

    let minimal_with_file = TestRepo::builder()
        .file("README.md", "hello\n")
        .git(GitSetup::Minimal)
        .build()?;
    assert!(minimal_with_file.root().join(".git").is_dir());
    assert!(!minimal_with_file.root().join(".npmrc").exists());
    assert_eq!(commit_subjects(&minimal_with_file)?, vec!["Initial"]);
    assert!(
        minimal_with_file
            .git(&["status", "--porcelain"])?
            .stdout
            .is_empty()
    );

    let no_git = TestRepo::builder()
        .file("package.json", "{}\n")
        .package_manager("pnpm@9.0.0")
        .git(GitSetup::None)
        .build()?;
    assert!(!no_git.root().join(".git").exists());
    assert!(!no_git.root().join(".npmrc").exists());
    let pkg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(no_git.root().join("package.json"))?)?;
    assert_eq!(pkg["packageManager"], "pnpm@9.0.0");

    Ok(())
}

#[test]
fn build_in_populates_caller_owned_directory() -> Result<()> {
    let outer = tempfile::tempdir()?;
    let target = outer.path().join("nested").join("repo");

    TestRepo::builder()
        .file("package.json", r#"{"name":"custom"}"#)
        .package_manager("npm@10.5.0")
        .git(GitSetup::Minimal)
        .build_in(&target)?;

    assert!(target.join(".git").is_dir());
    assert!(!target.join(".npmrc").exists());
    let pkg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(target.join("package.json"))?)?;
    assert_eq!(pkg["packageManager"], "npm@10.5.0");

    Ok(())
}

#[test]
fn build_in_errors_when_install_deps_has_no_package_manager() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let result = TestRepo::builder()
        .file("package.json", r#"{"name":"no-pm"}"#)
        .install_deps(true)
        .build_in(dir.path());
    assert!(result.is_err());

    Ok(())
}

#[test]
fn write_file_commit_all_and_staged_commit_handle_noop_and_changes() -> Result<()> {
    let repo = TestRepo::builder().git(GitSetup::Minimal).build()?;

    repo.commit_all("noop commit")?;
    assert_eq!(commit_subjects(&repo)?, vec!["Initial"]);

    repo.write_file("packages/a/file.txt", "v1\n")?;
    repo.commit_all("add a")?;
    assert_eq!(commit_subjects(&repo)?, vec!["add a", "Initial"]);
    assert!(repo.git(&["status", "--porcelain"])?.stdout.is_empty());

    git_commit_staged_if_changed(repo.root(), "noop staged")?;
    assert_eq!(commit_subjects(&repo)?, vec!["add a", "Initial"]);

    repo.write_file("packages/a/file.txt", "v2\n")?;
    repo.git(&["add", "packages/a/file.txt"])?;
    git_commit_staged_if_changed(repo.root(), "update a")?;
    assert_eq!(
        commit_subjects(&repo)?,
        vec!["update a", "add a", "Initial"]
    );

    assert!(repo.git(&["rev-parse", "--verify", "no-such-ref"]).is_err());

    Ok(())
}

#[test]
fn dropping_test_repo_cleans_up_sibling_corepack_dir() -> Result<()> {
    let repo = TestRepo::builder().git(GitSetup::None).build()?;
    let root_path = repo.root().to_path_buf();
    let config_path = repo.config_dir().to_path_buf();
    let corepack_dir = corepack_dir_for_test_dir(&root_path)?;

    fs::create_dir_all(&corepack_dir)?;
    fs::write(corepack_dir.join("shim"), "shim")?;
    assert!(corepack_dir.exists());

    drop(repo);

    assert!(!corepack_dir.exists());
    assert!(!root_path.exists());
    assert!(!config_path.exists());

    Ok(())
}

const ENV_INSPECT_SCRIPT: &str = r#"
const fs = require("fs");
const outPath = process.argv[2];
const keys = [
  "TURBO_TOKEN",
  "TURBO_TEAM",
  "TURBO_API",
  "TURBO_CONFIG_DIR_PATH",
  "TURBO_GLOBAL_WARNING_DISABLED",
  "TURBO_PRINT_VERSION_DISABLED",
  "RUSTC_WRAPPER",
  "VERCEL_ARTIFACTS_OWNER",
  "VERCEL_ARTIFACTS_TOKEN",
  "DO_NOT_TRACK",
  "NPM_CONFIG_UPDATE_NOTIFIER",
  "COREPACK_ENABLE_DOWNLOAD_PROMPT",
  "COREPACK_HOME",
  "CI",
  "GITHUB_ACTIONS",
  "TESTKIT_PASSTHROUGH",
  "SOME_ENV_VAR",
];
const env = {};
for (const key of keys) {
  env[key] = Object.prototype.hasOwnProperty.call(process.env, key)
    ? process.env[key]
    : null;
}
fs.writeFileSync(
  outPath,
  JSON.stringify({
    cwd: process.cwd(),
    path: process.env.PATH || "",
    env,
  })
);
"#;

fn read_json_file(path: &Path) -> Result<serde_json::Value> {
    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

fn canonical_snapshot_cwd(snapshot: &serde_json::Value) -> Result<PathBuf> {
    let raw = snapshot["cwd"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing string `cwd` in snapshot: {snapshot}"))?;
    Ok(PathBuf::from(raw).canonicalize()?)
}

#[test]
#[allow(clippy::disallowed_methods)]
fn in_process_and_subprocess_runs_match_independent_env_isolation() -> Result<()> {
    let node = which::which("node")?;
    let repo = TestRepo::builder()
        .file(
            "package.json",
            r#"{"name":"synthetic","private":true,"packageManager":"npm@10.5.0","workspaces":["apps/*"]}"#,
        )
        .file(
            "apps/web/package.json",
            r#"{"name":"web","scripts":{"build":"node inspect.cjs inproc-env.json"}}"#,
        )
        .file("apps/web/inspect.cjs", ENV_INSPECT_SCRIPT)
        .file(
            "turbo.json",
            r#"{"tasks":{"build":{"cache":false}}}"#,
        )
        .build()?;

    let corepack_dir = sibling_corepack_path(repo.root())?;
    let repo_root_canonical = repo.root().canonicalize()?;
    let web_dir_canonical = repo.root().join("apps/web").canonicalize()?;
    let config_dir_str = repo.config_dir().to_string_lossy().into_owned();

    temp_env::with_vars(
        [
            ("TURBO_TOKEN", Some("ambient-token")),
            ("TURBO_TEAM", Some("ambient-team")),
            ("TURBO_API", Some("https://ambient.example")),
            ("TURBO_CONFIG_DIR_PATH", Some("/ambient/config")),
            ("TURBO_GLOBAL_WARNING_DISABLED", Some("0")),
            ("TURBO_PRINT_VERSION_DISABLED", Some("0")),
            ("RUSTC_WRAPPER", Some("ambient-sccache")),
            ("VERCEL_ARTIFACTS_OWNER", Some("ambient-owner")),
            ("VERCEL_ARTIFACTS_TOKEN", Some("ambient-artifacts")),
            ("DO_NOT_TRACK", Some("0")),
            ("NPM_CONFIG_UPDATE_NOTIFIER", Some("true")),
            ("COREPACK_ENABLE_DOWNLOAD_PROMPT", Some("1")),
            ("COREPACK_HOME", None),
            ("CI", Some("1")),
            ("GITHUB_ACTIONS", Some("true")),
            ("TESTKIT_PASSTHROUGH", Some("host-value")),
            ("SOME_ENV_VAR", None),
        ],
        || -> Result<()> {
            for with_corepack in [false, true] {
                if with_corepack {
                    fs::create_dir_all(&corepack_dir)?;
                }

                let sub_out = repo.root().join("sub-env.json");
                let mut cmd = repo.turbo_with_binary(&node);
                cmd.args(["apps/web/inspect.cjs", "sub-env.json"])
                    .env("SOME_ENV_VAR", "hi");
                let output = cmd.output()?;
                assert!(
                    output.status.success(),
                    "subprocess inspect failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );

                let outcome = repo.run_with_env(
                    &[
                        "run",
                        "build",
                        "--env-mode=loose",
                        "--output-logs=none",
                        "--filter=web",
                    ],
                    &[("SOME_ENV_VAR", "hi")],
                )?;
                assert_eq!(outcome.exit_code(), 0);
                assert_eq!((outcome.cached(), outcome.attempted()), (0, 1));
                assert_eq!(outcome.success(), 1);

                let expected_env = serde_json::json!({
                    "TURBO_TOKEN": null,
                    "TURBO_TEAM": null,
                    "TURBO_API": null,
                    "TURBO_CONFIG_DIR_PATH": config_dir_str,
                    "TURBO_GLOBAL_WARNING_DISABLED": "1",
                    "TURBO_PRINT_VERSION_DISABLED": "1",
                    "RUSTC_WRAPPER": null,
                    "VERCEL_ARTIFACTS_OWNER": null,
                    "VERCEL_ARTIFACTS_TOKEN": null,
                    "DO_NOT_TRACK": "1",
                    "NPM_CONFIG_UPDATE_NOTIFIER": "false",
                    "COREPACK_ENABLE_DOWNLOAD_PROMPT": "0",
                    "CI": null,
                    "GITHUB_ACTIONS": null,
                    "TESTKIT_PASSTHROUGH": "host-value",
                    "SOME_ENV_VAR": "hi",
                });

                let mut sub_snapshot = read_json_file(&sub_out)?;
                let mut inproc_snapshot =
                    read_json_file(&repo.root().join("apps/web/inproc-env.json"))?;

                let sub_corepack_home = sub_snapshot["env"]
                    .as_object_mut()
                    .and_then(|env| env.remove("COREPACK_HOME"))
                    .unwrap_or(serde_json::Value::Null);
                let inproc_corepack_home = inproc_snapshot["env"]
                    .as_object_mut()
                    .and_then(|env| env.remove("COREPACK_HOME"))
                    .unwrap_or(serde_json::Value::Null);
                if with_corepack {
                    let sub_home_str = sub_corepack_home
                        .as_str()
                        .expect("subprocess COREPACK_HOME set");
                    assert_independent_corepack_home(sub_home_str);
                    assert_eq!(inproc_corepack_home, sub_corepack_home);
                } else {
                    assert_eq!(sub_corepack_home, serde_json::Value::Null);
                    assert_eq!(inproc_corepack_home, serde_json::Value::Null);
                }

                assert_eq!(sub_snapshot["env"], expected_env);
                assert_eq!(inproc_snapshot["env"], expected_env);
                assert_eq!(canonical_snapshot_cwd(&sub_snapshot)?, repo_root_canonical);
                assert_eq!(canonical_snapshot_cwd(&inproc_snapshot)?, web_dir_canonical);

                let sub_path: Vec<PathBuf> =
                    std::env::split_paths(sub_snapshot["path"].as_str().unwrap_or_default())
                        .collect();
                let inproc_path: Vec<PathBuf> =
                    std::env::split_paths(inproc_snapshot["path"].as_str().unwrap_or_default())
                        .collect();
                if with_corepack {
                    assert_eq!(sub_path.first(), Some(&corepack_dir));
                    // `npm` prepends local `node_modules/.bin` entries ahead of the
                    // isolated `PATH` it inherits from `turbo`, so the Corepack shim
                    // directory sits ahead of the inherited host `PATH` entries.
                    assert!(
                        inproc_path.contains(&corepack_dir),
                        "expected in-process task PATH to contain {}: {inproc_path:?}",
                        corepack_dir.display()
                    );
                } else {
                    assert!(!sub_path.contains(&corepack_dir));
                    assert!(!inproc_path.contains(&corepack_dir));
                }
            }

            assert_eq!(
                std::env::var("TURBO_TOKEN").ok().as_deref(),
                Some("ambient-token")
            );
            assert_eq!(std::env::var("CI").ok().as_deref(), Some("1"));
            assert_eq!(
                std::env::var("TURBO_CONFIG_DIR_PATH").ok().as_deref(),
                Some("/ambient/config")
            );
            assert!(std::env::var_os("SOME_ENV_VAR").is_none());

            Ok(())
        },
    )?;

    Ok(())
}

const CONSECUTIVE_RECORD_SCRIPT: &str = r#"
const fs = require("fs");
const outPath = process.argv[2];
const marker = process.env.OUTPUT_MARKER;
if (marker) {
  fs.writeFileSync(marker, process.env.SHARED_OVERRIDE || "");
}
const read = (key) =>
  Object.prototype.hasOwnProperty.call(process.env, key)
    ? process.env[key]
    : null;
fs.writeFileSync(
  outPath,
  JSON.stringify({
    cwd: process.cwd(),
    path: process.env.PATH || "",
    only_a: read("FIXTURE_ONLY_A"),
    only_b: read("FIXTURE_ONLY_B"),
    shared: read("SHARED_OVERRIDE"),
    team: read("TURBO_TEAM"),
    after_err: read("LEAK_AFTER_ERROR"),
    config_dir: read("TURBO_CONFIG_DIR_PATH"),
    corepack_home: read("COREPACK_HOME"),
  })
);
"#;

fn build_consecutive_fixture() -> Result<TestRepo> {
    TestRepo::builder()
        .file(
            "package.json",
            r#"{"name":"consecutive","private":true,"packageManager":"npm@10.5.0","workspaces":["apps/*"]}"#,
        )
        .file(
            "apps/web/package.json",
            r#"{"name":"web","scripts":{"build":"node record.cjs inproc-out.json"}}"#,
        )
        .file("apps/web/record.cjs", CONSECUTIVE_RECORD_SCRIPT)
        .file("turbo.json", r#"{"tasks":{"build":{"cache":false}}}"#)
        .build()
}

#[test]
#[allow(clippy::disallowed_methods)]
fn consecutive_fixtures_do_not_share_overrides_cwd_or_outputs() -> Result<()> {
    let node = which::which("node")?;
    let initial_cwd = std::env::current_dir()?;

    let repo_a = build_consecutive_fixture()?;
    let repo_b = build_consecutive_fixture()?;

    let root_a = repo_a.root().canonicalize()?;
    let root_b = repo_b.root().canonicalize()?;
    let web_a = repo_a.root().join("apps/web").canonicalize()?;
    let web_b = repo_b.root().join("apps/web").canonicalize()?;
    let config_a = repo_a.config_dir().to_path_buf();
    let config_b = repo_b.config_dir().to_path_buf();
    assert_ne!(root_a, root_b);
    assert_ne!(config_a.canonicalize()?, config_b.canonicalize()?);

    fs::write(config_a.join("sentinel-a.txt"), "from-a")?;
    let corepack_a = sibling_corepack_path(repo_a.root())?;
    let corepack_b = sibling_corepack_path(repo_b.root())?;
    assert_ne!(corepack_a, corepack_b);
    fs::create_dir_all(&corepack_a)?;

    temp_env::with_vars(
        [
            ("COREPACK_HOME", None::<&str>),
            ("FIXTURE_ONLY_A", None),
            ("FIXTURE_ONLY_B", None),
            ("SHARED_OVERRIDE", None),
            ("LEAK_AFTER_ERROR", None),
            ("OUTPUT_MARKER", None),
        ],
        || -> Result<()> {
            let mut sub_a = repo_a.turbo_with_binary(&node);
            sub_a
                .args(["apps/web/record.cjs", "sub-out.json"])
                .env("FIXTURE_ONLY_A", "only-a")
                .env("SHARED_OVERRIDE", "from-a")
                .env("TURBO_TEAM", "team-a")
                .env("OUTPUT_MARKER", "sub-a.txt");
            let status_a = sub_a.output()?;
            assert!(
                status_a.status.success(),
                "fixture A subprocess failed: {}",
                String::from_utf8_lossy(&status_a.stderr)
            );

            let outcome_a = repo_a.run_with_env(
                &[
                    "run",
                    "build",
                    "--env-mode=loose",
                    "--output-logs=none",
                    "--filter=web",
                ],
                &[
                    ("FIXTURE_ONLY_A", "only-a"),
                    ("SHARED_OVERRIDE", "from-a"),
                    ("TURBO_TEAM", "team-a"),
                    ("OUTPUT_MARKER", "inproc-a.txt"),
                ],
            )?;
            assert_eq!(outcome_a.exit_code(), 0);

            let failing_a = repo_a.run_with_env(
                &["run", "--no-such-turbo-flag"],
                &[("LEAK_AFTER_ERROR", "must-not-leak")],
            );
            assert!(
                failing_a.is_err(),
                "invalid flag should return an error before restoring env"
            );

            for key in [
                "FIXTURE_ONLY_A",
                "SHARED_OVERRIDE",
                "LEAK_AFTER_ERROR",
                "OUTPUT_MARKER",
            ] {
                assert!(
                    std::env::var_os(key).is_none(),
                    "{key} leaked into host process env after fixture A"
                );
            }
            assert_eq!(std::env::current_dir()?, initial_cwd);

            assert!(!config_b.join("sentinel-a.txt").exists());
            assert!(!corepack_b.exists());
            assert!(!repo_b.root().join("sub-out.json").exists());
            assert!(!repo_b.root().join("sub-a.txt").exists());
            assert!(!repo_b.root().join("apps/web/inproc-out.json").exists());
            assert!(!repo_b.root().join("apps/web/inproc-a.txt").exists());

            let mut sub_b = repo_b.turbo_with_binary(&node);
            sub_b
                .args(["apps/web/record.cjs", "sub-out.json"])
                .env("FIXTURE_ONLY_B", "only-b")
                .env("SHARED_OVERRIDE", "from-b")
                .env("OUTPUT_MARKER", "sub-b.txt");
            let status_b = sub_b.output()?;
            assert!(
                status_b.status.success(),
                "fixture B subprocess failed: {}",
                String::from_utf8_lossy(&status_b.stderr)
            );

            let outcome_b = repo_b.run_with_env(
                &[
                    "run",
                    "build",
                    "--env-mode=loose",
                    "--output-logs=none",
                    "--filter=web",
                ],
                &[
                    ("FIXTURE_ONLY_B", "only-b"),
                    ("SHARED_OVERRIDE", "from-b"),
                    ("OUTPUT_MARKER", "inproc-b.txt"),
                ],
            )?;
            assert_eq!(outcome_b.exit_code(), 0);

            let expected_a_config = config_a.to_string_lossy().into_owned();
            let expected_b_config = config_b.to_string_lossy().into_owned();

            let sub_a_json = read_json_file(&repo_a.root().join("sub-out.json"))?;
            let inproc_a_json = read_json_file(&repo_a.root().join("apps/web/inproc-out.json"))?;
            let sub_a_corepack_home = sub_a_json["corepack_home"]
                .as_str()
                .expect("fixture A subprocess COREPACK_HOME set");
            assert_independent_corepack_home(sub_a_corepack_home);
            for snapshot in [&sub_a_json, &inproc_a_json] {
                assert_eq!(snapshot["only_a"], "only-a");
                assert_eq!(snapshot["only_b"], serde_json::Value::Null);
                assert_eq!(snapshot["shared"], "from-a");
                assert_eq!(snapshot["team"], "team-a");
                assert_eq!(snapshot["config_dir"], expected_a_config);
                assert_eq!(snapshot["corepack_home"], sub_a_corepack_home);
            }
            let sub_a_path: Vec<PathBuf> =
                std::env::split_paths(sub_a_json["path"].as_str().unwrap_or_default()).collect();
            let inproc_a_path: Vec<PathBuf> =
                std::env::split_paths(inproc_a_json["path"].as_str().unwrap_or_default()).collect();
            assert_eq!(sub_a_path.first(), Some(&corepack_a));
            assert!(inproc_a_path.contains(&corepack_a));
            assert_eq!(canonical_snapshot_cwd(&sub_a_json)?, root_a);
            assert_eq!(canonical_snapshot_cwd(&inproc_a_json)?, web_a);

            let sub_b_json = read_json_file(&repo_b.root().join("sub-out.json"))?;
            let inproc_b_json = read_json_file(&repo_b.root().join("apps/web/inproc-out.json"))?;
            for snapshot in [&sub_b_json, &inproc_b_json] {
                assert_eq!(snapshot["only_a"], serde_json::Value::Null);
                assert_eq!(snapshot["only_b"], "only-b");
                assert_eq!(snapshot["shared"], "from-b");
                assert_eq!(snapshot["team"], serde_json::Value::Null);
                assert_eq!(snapshot["after_err"], serde_json::Value::Null);
                assert_eq!(snapshot["config_dir"], expected_b_config);
                assert_eq!(snapshot["corepack_home"], serde_json::Value::Null);
                let entries: Vec<PathBuf> =
                    std::env::split_paths(snapshot["path"].as_str().unwrap_or_default()).collect();
                assert!(!entries.contains(&corepack_a));
            }
            assert_eq!(canonical_snapshot_cwd(&sub_b_json)?, root_b);
            assert_eq!(canonical_snapshot_cwd(&inproc_b_json)?, web_b);

            assert_eq!(
                fs::read_to_string(repo_a.root().join("sub-a.txt"))?,
                "from-a"
            );
            assert_eq!(
                fs::read_to_string(repo_a.root().join("apps/web/inproc-a.txt"))?,
                "from-a"
            );
            assert!(!repo_a.root().join("sub-b.txt").exists());
            assert!(!repo_a.root().join("apps/web/inproc-b.txt").exists());

            assert_eq!(
                fs::read_to_string(repo_b.root().join("sub-b.txt"))?,
                "from-b"
            );
            assert_eq!(
                fs::read_to_string(repo_b.root().join("apps/web/inproc-b.txt"))?,
                "from-b"
            );
            assert!(!repo_b.root().join("sub-a.txt").exists());
            assert!(!repo_b.root().join("apps/web/inproc-a.txt").exists());

            let root_a_raw = repo_a.root().to_path_buf();
            drop(repo_a);
            assert!(!root_a_raw.exists());
            assert!(!config_a.exists());
            assert!(!corepack_a.exists());

            assert!(repo_b.root().is_dir());
            assert!(repo_b.config_dir().is_dir());
            assert_eq!(
                fs::read_to_string(repo_b.root().join("apps/web/inproc-b.txt"))?,
                "from-b"
            );
            assert_eq!(std::env::current_dir()?, initial_cwd);

            Ok(())
        },
    )?;

    Ok(())
}

#[test]
fn in_process_run_selects_managed_tools_for_a_locked_repository() -> Result<()> {
    let repo = TestRepo::builder()
        .file(
            "package.json",
            r#"{"name":"synthetic","private":true,"packageManager":"npm@10.5.0","workspaces":["apps/*"]}"#,
        )
        .file(
            "apps/web/package.json",
            r#"{"name":"web","scripts":{"build":"exit 0"}}"#,
        )
        .file(
            "turbo.json",
            r#"{"futureFlags":{"experimentalSetup":true},"tasks":{"build":{"cache":false}}}"#,
        )
        .file("turbo.lock", "{not a lock}")
        .build()?;

    let error = repo
        .run(&["run", "build"])
        .expect_err("a malformed turbo.lock must fail managed selection");
    let error = format!("{error:#}");
    assert!(error.contains("turbo setup"), "{error}");
    Ok(())
}
