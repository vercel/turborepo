use std::{
    collections::{BTreeSet, HashMap},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use turborepo_testkit::{
    GitSetup, TestRepo, copy_dir_all, corepack_dir_for_test_dir, corepack_home,
    git_commit_staged_if_changed, turbo_command_with_binary,
};

fn commit_subjects(repo: &TestRepo) -> Result<Vec<String>> {
    let output = repo.git(&["log", "--format=%s"])?;
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(ToOwned::to_owned)
        .collect())
}

fn command_env_map(cmd: &std::process::Command) -> HashMap<OsString, Option<OsString>> {
    cmd.get_envs()
        .map(|(k, v)| (k.to_os_string(), v.map(ToOwned::to_owned)))
        .collect()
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

#[cfg(unix)]
#[test]
fn copy_dir_all_preserves_symlinks() -> Result<()> {
    use std::os::unix::fs::symlink;

    let src = tempfile::tempdir()?;
    let dst = tempfile::tempdir()?;

    fs::write(src.path().join("target.txt"), "data")?;
    fs::create_dir(src.path().join("sub"))?;
    fs::write(src.path().join("sub/nested.txt"), "nested")?;
    symlink("target.txt", src.path().join("file_link"))?;
    symlink("sub", src.path().join("dir_link"))?;

    copy_dir_all(src.path(), dst.path())?;

    let file_link = dst.path().join("file_link");
    let dir_link = dst.path().join("dir_link");
    assert!(fs::symlink_metadata(&file_link)?.file_type().is_symlink());
    assert_eq!(fs::read_link(&file_link)?, PathBuf::from("target.txt"));
    assert!(fs::symlink_metadata(&dir_link)?.file_type().is_symlink());
    assert_eq!(fs::read_link(&dir_link)?, PathBuf::from("sub"));

    Ok(())
}

#[test]
fn turbo_command_enforces_env_policy_and_wires_corepack_when_present() -> Result<()> {
    let repo = TestRepo::builder().git(GitSetup::None).build()?;
    let fake_bin = Path::new("fake-turbo");

    let bare_cmd = turbo_command_with_binary(fake_bin, repo.root());
    assert_eq!(bare_cmd.get_current_dir(), Some(repo.root()));
    let bare_envs = command_env_map(&bare_cmd);
    assert!(
        bare_envs
            .get(&OsString::from("TURBO_CONFIG_DIR_PATH"))
            .is_none_or(Option::is_none),
        "an inherited TURBO_CONFIG_DIR_PATH must be removed, not left set"
    );
    assert!(
        bare_envs
            .get(&OsString::from("COREPACK_HOME"))
            .is_none_or(Option::is_none),
        "an inherited COREPACK_HOME must be removed, not left set"
    );

    let repo_cmd = repo.turbo_with_binary(fake_bin);
    assert_eq!(repo_cmd.get_current_dir(), Some(repo.root()));
    let envs = command_env_map(&repo_cmd);
    assert_eq!(
        envs.get(&OsString::from("TURBO_CONFIG_DIR_PATH")),
        Some(&Some(repo.config_dir().as_os_str().to_os_string()))
    );
    assert_eq!(
        envs.get(&OsString::from("TURBO_GLOBAL_WARNING_DISABLED")),
        Some(&Some(OsString::from("1")))
    );
    assert_eq!(
        envs.get(&OsString::from("TURBO_PRINT_VERSION_DISABLED")),
        Some(&Some(OsString::from("1")))
    );
    assert_eq!(
        envs.get(&OsString::from("DO_NOT_TRACK")),
        Some(&Some(OsString::from("1")))
    );
    assert_eq!(
        envs.get(&OsString::from("NPM_CONFIG_UPDATE_NOTIFIER")),
        Some(&Some(OsString::from("false")))
    );
    assert_eq!(
        envs.get(&OsString::from("COREPACK_ENABLE_DOWNLOAD_PROMPT")),
        Some(&Some(OsString::from("0")))
    );
    assert_eq!(envs.get(&OsString::from("CI")), Some(&None));
    assert_eq!(envs.get(&OsString::from("GITHUB_ACTIONS")), Some(&None));

    let corepack_dir = corepack_dir_for_test_dir(repo.root())?;
    fs::create_dir_all(&corepack_dir)?;

    let wired_cmd = repo.turbo_with_binary(fake_bin);
    let wired_envs = command_env_map(&wired_cmd);
    assert_eq!(
        wired_envs.get(&OsString::from("COREPACK_HOME")),
        Some(&Some(corepack_home().into_os_string()))
    );
    let path_value = wired_envs
        .get(&OsString::from("PATH"))
        .and_then(|v| v.as_ref())
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_default();
    let expected_prefix = format!(
        "{}{}",
        corepack_dir.display(),
        if cfg!(windows) { ";" } else { ":" }
    );
    assert!(
        path_value.starts_with(&expected_prefix),
        "expected PATH `{path_value}` to start with `{expected_prefix}`"
    );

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

#[test]
fn corepack_dir_for_test_dir_rejects_path_without_file_name() {
    let root = if cfg!(windows) {
        Path::new(r"C:\")
    } else {
        Path::new("/")
    };
    assert!(corepack_dir_for_test_dir(root).is_err());
}

#[cfg(unix)]
#[test]
fn spawned_child_observes_isolated_env_and_working_directory() -> Result<()> {
    let repo = TestRepo::builder().git(GitSetup::None).build()?;
    let sh = which::which("sh")?;

    let mut cmd = repo.turbo_with_binary(&sh);
    cmd.args([
        "-c",
        concat!(
            "printf 'CONFIG=%s\\n' \"${TURBO_CONFIG_DIR_PATH-UNSET}\";",
            "printf 'GLOBAL_WARN=%s\\n' \"${TURBO_GLOBAL_WARNING_DISABLED-UNSET}\";",
            "printf 'PRINT_VER=%s\\n' \"${TURBO_PRINT_VERSION_DISABLED-UNSET}\";",
            "printf 'DNT=%s\\n' \"${DO_NOT_TRACK-UNSET}\";",
            "printf 'NPM_NOTIFIER=%s\\n' \"${NPM_CONFIG_UPDATE_NOTIFIER-UNSET}\";",
            "printf 'COREPACK_PROMPT=%s\\n' \"${COREPACK_ENABLE_DOWNLOAD_PROMPT-UNSET}\";",
            "printf 'CI=%s\\n' \"${CI-UNSET}\";",
            "printf 'GHA=%s\\n' \"${GITHUB_ACTIONS-UNSET}\";",
            "pwd -P"
        ),
    ]);

    let output = cmd.output()?;
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 9, "unexpected child output:\n{stdout}");
    assert_eq!(lines[0], format!("CONFIG={}", repo.config_dir().display()));
    assert_eq!(lines[1], "GLOBAL_WARN=1");
    assert_eq!(lines[2], "PRINT_VER=1");
    assert_eq!(lines[3], "DNT=1");
    assert_eq!(lines[4], "NPM_NOTIFIER=false");
    assert_eq!(lines[5], "COREPACK_PROMPT=0");
    assert_eq!(lines[6], "CI=UNSET");
    assert_eq!(lines[7], "GHA=UNSET");
    assert_eq!(PathBuf::from(lines[8]), repo.root().canonicalize()?);

    Ok(())
}

#[test]
fn in_process_run_executes_tasks_with_the_isolated_env_policy() -> Result<()> {
    let repo = TestRepo::builder()
        .file(
            "package.json",
            r#"{"name":"synthetic","private":true,"packageManager":"npm@10.5.0","workspaces":["apps/*"]}"#,
        )
        .file(
            "apps/web/package.json",
            r#"{"name":"web","scripts":{"build":"node -e \"require('fs').writeFileSync('env.json', JSON.stringify({ci: process.env.CI ?? null, token: process.env.TURBO_TOKEN ?? null, some: process.env.SOME_ENV_VAR ?? null}))\""}}"#,
        )
        .file(
            "turbo.json",
            r#"{"globalEnv":["SOME_ENV_VAR"],"tasks":{"build":{"cache":false}}}"#,
        )
        .build()?;

    let outcome = temp_env::with_var("TURBO_TOKEN", Some("leak"), || {
        repo.run_with_env(
            &["run", "build", "--output-logs=none", "--filter=web"],
            &[("SOME_ENV_VAR", "hi")],
        )
    })?;

    assert_eq!(outcome.exit_code(), 0);
    assert_eq!((outcome.cached(), outcome.attempted()), (0, 1));
    assert_eq!(outcome.success(), 1);

    let env: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(repo.root().join("apps/web/env.json"))?)?;
    assert_eq!(env["ci"], serde_json::Value::Null);
    assert_eq!(env["token"], serde_json::Value::Null);
    assert_eq!(env["some"], "hi");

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
