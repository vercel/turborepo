#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::check_json_output;

fn turbo_command(dir: &std::path::Path) -> assert_cmd::Command {
    assert_cmd::Command::from_std(
        turborepo_testkit::turbo_command(dir).expect("turbo binary not found"),
    )
}

#[test]
fn root_inspection_and_printing_scripts_are_not_recursive() -> Result<(), anyhow::Error> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    std::fs::write(
        root.join("package.json"),
        r#"{
        "name": "root-recursion-repro", "private": true,
        "packageManager": "npm@10.5.0", "workspaces": ["packages/*"],
        "scripts": {
            "boundaries": "turbo boundaries",
            "echo-turbo": "echo turbo",
            "printf-turbo": "printf turbo",
            "query": "turbo query \"{ packages { items { name } } }\"",
            "ls": "turbo ls --output=json",
            "info": "turbo info",
            "bin": "turbo bin",
            "help": "turbo --help",
            "short-help": "turbo -h",
            "version": "turbo --version",
            "recursive": "turbo run recursive --dry=json",
            "wrapper-script": "pnpm x turbo boundaries",
            "x": "node -e \"require('fs').writeFileSync('wrapper-dispatched', 'yes')\" && turbo run recursive --dry=json"
        }
    }"#,
    )?;
    std::fs::write(
        root.join("package-lock.json"),
        r#"{
        "name": "root-recursion-repro", "lockfileVersion": 3,
        "packages": {
            "": {"name": "root-recursion-repro", "workspaces": ["packages/*"]},
            "packages/demo": {"name": "demo", "version": "1.0.0"},
            "node_modules/demo": {"resolved": "packages/demo", "link": true}
        }
    }"#,
    )?;
    std::fs::create_dir_all(root.join("packages/demo"))?;
    std::fs::write(
        root.join("packages/demo/package.json"),
        r#"{"name": "demo", "version": "1.0.0", "private": true}"#,
    )?;
    let turbo = turborepo_testkit::turbo_binary().expect("turbo binary");
    let turbo_display = turbo.display().to_string();
    let bin_dir = turbo
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Turbo binary has no parent directory"))?;
    let path = turborepo_testkit::setup::prepend_to_path(bin_dir);
    // Each check spawns turbo -> npm -> turbo, which is slow on Windows. Run
    // them as one parallel invocation; the bound only catches real hangs.
    let timeout = std::time::Duration::from_secs(if cfg!(windows) { 120 } else { 60 });
    let version = turborepo_cli::get_version();
    let mut checks = vec![
        ("boundaries", "no issues found"),
        ("echo-turbo", "turbo"),
        ("query", "\"demo\""),
        ("ls", "\"demo\""),
        ("info", "Package manager: npm"),
        ("bin", turbo_display.as_str()),
        ("help", "Usage: turbo"),
        ("short-help", "Usage: turbo"),
        ("version", version),
    ];
    if !cfg!(windows) {
        checks.push(("printf-turbo", "turbo"));
    }
    let tasks: std::collections::BTreeMap<_, _> = checks
        .iter()
        .map(|(task, _)| (format!("//#{}", task), serde_json::json!({"cache": false})))
        .chain(
            ["recursive", "wrapper-script"]
                .into_iter()
                .map(|task| (format!("//#{}", task), serde_json::json!({"cache": false}))),
        )
        .collect();
    std::fs::write(
        root.join("turbo.json"),
        serde_json::to_vec(&serde_json::json!({"tasks": tasks}))?,
    )?;
    let output = turbo_command(root)
        .env("PATH", &path)
        .arg("run")
        .args(checks.iter().map(|(task, _)| *task))
        .args(["--filter=//", "--skip-infer", "--continue"])
        .timeout(timeout)
        .output()?;
    let combined = turborepo_testkit::combined_output(&output);
    assert!(
        output.status.success(),
        "exited with {:?}: {combined}",
        output.status
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for (task, expected) in checks {
        // Skip npm's `> script` echo lines so only the script's output counts.
        let prefix = format!("//:{task}: ");
        let ran = stdout
            .lines()
            .filter_map(|line| line.strip_prefix(&prefix))
            .filter(|line| !line.starts_with("> "))
            .any(|line| line.contains(expected));
        assert!(ran, "{task} did not print {expected:?}: {combined}");
    }
    // The child would only produce a dry run if accidentally dispatched, so a
    // broken guard cannot start an unbounded recursive process tree in CI.
    for task in ["recursive", "wrapper-script"] {
        let output = turbo_command(root)
            .env("PATH", &path)
            .args(["run", task, "--filter=//", "--skip-infer"])
            .timeout(timeout)
            .output()?;
        let combined = turborepo_testkit::combined_output(&output);
        assert!(
            !output.status.success(),
            "{task} exited with {:?}: {combined}",
            output.status
        );
        assert!(
            combined.contains("recursive_turbo_invocations"),
            "{combined}"
        );
        assert!(
            !root.join("wrapper-dispatched").exists(),
            "a package script was dispatched before the recursion guard: {combined}"
        );
    }
    Ok(())
}

#[test]
fn test_boundaries() -> Result<(), anyhow::Error> {
    check_json_output!(
        "boundaries",
        "npm@10.5.0",
        "query",
        "get boundaries lints" => ["query { boundaries { items { message import } } }"],
    );

    Ok(())
}

#[test]
fn test_boundaries_tags() -> Result<(), anyhow::Error> {
    check_json_output!(
        "boundaries_tags",
        "npm@10.5.0",
        "query",
        "get boundaries lints" => ["query { boundaries { items { message import } } }"],
    );

    Ok(())
}

#[test]
fn test_boundaries_on_basic_monorepo() -> Result<(), anyhow::Error> {
    check_json_output!(
        "basic_monorepo",
        "npm@10.5.0",
        "query",
        "get boundaries lints" => ["query { boundaries { items { message import } } }"],
    );

    Ok(())
}

#[test]
fn test_boundaries_circular() -> Result<(), anyhow::Error> {
    check_json_output!(
        "boundaries_circular",
        "npm@10.5.0",
        "query",
        "get boundaries lints" => ["query { boundaries { items { message import } } }"],
    );

    Ok(())
}

fn setup_boundaries_command_repo(dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join("packages/web")).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("package-lock.json"),
        r#"{"name":"root","lockfileVersion":3,"packages":{"":{"name":"root","workspaces":["packages/*"]},"packages/web":{"name":"web"},"node_modules/web":{"resolved":"packages/web","link":true}}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("turbo.json"),
        r#"{"$schema":"https://turbo.build/schema.json"}"#,
    )
    .unwrap();
    std::fs::write(dir.join("packages/web/package.json"), r#"{"name":"web"}"#).unwrap();
    std::fs::write(
        dir.join("packages/web/index.ts"),
        "export const value = 1;\n",
    )
    .unwrap();
}

fn setup_boundaries_violation_repo(dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join("apps/web")).unwrap();
    std::fs::create_dir_all(dir.join("packages/unsafe-pkg")).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0","workspaces":["apps/*","packages/*"]}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("turbo.json"),
        r#"{"boundaries":{"tags":{"web":{"dependencies":{"deny":["unsafe"]}}}}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("apps/web/package.json"),
        r#"{"name":"web","dependencies":{"unsafe-pkg":"*"}}"#,
    )
    .unwrap();
    std::fs::write(dir.join("apps/web/turbo.json"), r#"{"tags":["web"]}"#).unwrap();
    std::fs::write(
        dir.join("apps/web/index.ts"),
        "import { value } from \"unsafe-pkg\";\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("packages/unsafe-pkg/package.json"),
        r#"{"name":"unsafe-pkg"}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("packages/unsafe-pkg/turbo.json"),
        r#"{"tags":["unsafe"]}"#,
    )
    .unwrap();
}

fn run_boundaries(
    dir: &std::path::Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> std::process::Output {
    let mut command = turbo_command(dir);
    command.args(["--skip-infer", "boundaries"]).args(args);
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().expect("run turbo boundaries")
}

#[test]
fn boundaries_command_reports_clean_repository() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_boundaries_command_repo(tempdir.path());

    let output = run_boundaries(tempdir.path(), &[], &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("no issues found"),
        "expected clean output, got: {stdout}"
    );
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn boundaries_command_preserves_filter_flag() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_boundaries_command_repo(tempdir.path());

    let output = run_boundaries(tempdir.path(), &["--filter", "web"], &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("no issues found"),
        "expected clean output, got: {stdout}"
    );
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn boundaries_command_reports_missing_package_json() {
    let tempdir = tempfile::tempdir().unwrap();
    std::fs::write(tempdir.path().join("turbo.json"), "{}").unwrap();

    let output = run_boundaries(tempdir.path(), &[], &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "unexpected stdout: {stdout}");
    assert!(
        stderr.contains("Unable to read package.json"),
        "expected package discovery diagnostic, got: {stderr}"
    );
}

#[test]
fn boundaries_command_reports_tag_violation() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_boundaries_violation_repo(tempdir.path());

    let output = run_boundaries(tempdir.path(), &["--filter", "web"], &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stdout.contains("no issues found") && stdout.contains("issue"),
        "expected boundary issues, got: {stdout}"
    );
    assert!(
        stderr.contains("found with tag listed in denylist"),
        "expected tag violation diagnostic, got: {stderr}"
    );
}

#[test]
fn boundaries_command_preserves_ignore_flag() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_boundaries_command_repo(tempdir.path());
    std::fs::write(
        tempdir.path().join("packages/web/index.ts"),
        "import { missing } from \"missing-pkg\";\n",
    )
    .unwrap();

    let output = run_boundaries(tempdir.path(), &["--ignore=all"], &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("patching"),
        "expected ignore patch output, got: {stdout}"
    );
    let source = std::fs::read_to_string(tempdir.path().join("packages/web/index.ts")).unwrap();
    assert!(
        source.starts_with(
            "// @boundaries-ignore automatically added by `turbo boundaries --ignore=all`"
        ),
        "expected ignore comment in file, got: {source}"
    );
}

#[test]
fn boundaries_command_returns_before_running_on_invalid_concurrency() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_boundaries_command_repo(tempdir.path());

    let output = run_boundaries(tempdir.path(), &[], &[("TURBO_CONCURRENCY", "invalid")]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "unexpected stdout: {stdout}");
    assert!(
        stderr.contains("Invalid value for"),
        "expected run option error, got: {stderr}"
    );
    assert!(
        !stderr.contains("Unable to read package.json"),
        "command ran after context failed: {stderr}"
    );
}

#[test]
fn boundaries_does_not_open_cache_when_task_access_is_off() -> Result<(), anyhow::Error> {
    let tempdir = tempfile::tempdir()?;
    let dir = tempdir.path();
    turborepo_testkit::setup::setup_integration_test(dir, "basic_monorepo", "npm@10.5.0", false)?;

    let output = turborepo_testkit::run_turbo(dir, &["boundaries"]);
    assert!(
        output.status.success(),
        "{}",
        turborepo_testkit::combined_output(&output)
    );
    assert!(
        !dir.join(".turbo/cache").exists(),
        "boundaries opened a cache it does not use"
    );
    Ok(())
}
