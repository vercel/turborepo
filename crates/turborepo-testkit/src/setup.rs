#![allow(clippy::disallowed_methods)]

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};

use crate::repo::GitSetup;

/// Whether `tool` is on `PATH`. Returns `false` locally so a test can skip
/// with its usual message; in CI a missing tool panics instead of silently
/// reducing coverage.
#[allow(clippy::print_stderr)]
pub fn require_tool(tool: &str) -> bool {
    if which::which(tool).is_ok() {
        return true;
    }
    assert!(
        !turborepo_ci::is_ci(),
        "required tool `{tool}` is not on PATH in CI"
    );
    eprintln!("skipping: {tool} is not on PATH");
    false
}

/// The canonical path to the Cargo workspace this testkit is built in.
pub fn workspace_root() -> Result<PathBuf> {
    let root = match std::env::var_os("CARGO_WORKSPACE_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
    };
    root.canonicalize()
        .with_context(|| format!("failed to resolve workspace root from {}", root.display()))
}

fn fixtures_dir() -> Result<PathBuf> {
    Ok(workspace_root()?
        .join("turborepo-tests")
        .join("integration")
        .join("fixtures"))
}

/// Copies a named fixture from `turborepo-tests/integration/fixtures` into
/// `target_dir`.
pub fn copy_fixture(fixture: &str, target_dir: &Path) -> Result<()> {
    let src = fixtures_dir()?.join(fixture);
    if !src.exists() {
        anyhow::bail!("fixture not found: {}", src.display());
    }
    copy_dir_all(&src, target_dir)
}

/// Recursively copies `src` into `dst`, preserving symbolic links without
/// dereferencing them.
pub fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        // `DirEntry::file_type` does not follow symlinks.
        let file_type = entry.file_type()?;

        if file_type.is_symlink() {
            copy_symlink(&src_path, &dst_path)?;
        } else if file_type.is_dir() {
            copy_dir_all(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

fn copy_symlink(src: &Path, dst: &Path) -> Result<()> {
    let target = fs::read_link(src)?;

    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, dst)?;

    #[cfg(windows)]
    {
        if src.is_dir() {
            std::os::windows::fs::symlink_dir(&target, dst)?;
        } else {
            std::os::windows::fs::symlink_file(&target, dst)?;
        }
    }

    Ok(())
}

/// Runs `git` with `args` in `dir`, returning an error containing stdout and
/// stderr when the command exits non-zero.
pub fn git(dir: &Path, args: &[&str]) -> Result<Output> {
    let output = cmd("git")
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| {
            format!(
                "failed to execute git {} in {}",
                args.join(" "),
                dir.display()
            )
        })?;
    if !output.status.success() {
        anyhow::bail!(
            "git {} failed in {} with status {}\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            dir.display(),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
    Ok(output)
}

/// Commits tracked modifications in `dir` with `message`, or does nothing when
/// `git status --porcelain` is empty.
pub fn git_commit_if_changed(dir: &Path, message: &str) -> Result<()> {
    let status_output = git(dir, &["status", "--porcelain"])?;
    if !status_output.stdout.is_empty() {
        git(dir, &["commit", "-am", message, "--quiet"])?;
    }
    Ok(())
}

/// Commits staged changes in `dir` with `message`, or does nothing when the
/// index matches `HEAD`.
pub fn git_commit_staged_if_changed(dir: &Path, message: &str) -> Result<()> {
    let output = cmd("git")
        .args(["diff", "--cached", "--quiet"])
        .current_dir(dir)
        .output()
        .with_context(|| format!("failed to inspect staged git changes in {}", dir.display()))?;

    match output.status.code() {
        Some(0) => Ok(()),
        Some(1) => {
            git(dir, &["commit", "-m", message, "--quiet"])?;
            Ok(())
        }
        _ => anyhow::bail!(
            "git diff --cached --quiet failed in {} with status {}\nstdout:\n{}\nstderr:\n{}",
            dir.display(),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        ),
    }
}

pub(crate) fn init_git(target_dir: &Path, mode: GitSetup) -> Result<()> {
    if mode == GitSetup::None {
        return Ok(());
    }

    git(target_dir, &["init", "--quiet", "--initial-branch=main"])?;
    git(
        target_dir,
        &["config", "user.email", "turbo-test@example.com"],
    )?;
    git(target_dir, &["config", "user.name", "Turbo Test"])?;

    if mode == GitSetup::Standard {
        // `script-shell=bash` keeps script execution consistent across platforms;
        // `update-notifier=false` suppresses npm upgrade notices that flake tests.
        fs::write(
            target_dir.join(".npmrc"),
            "script-shell=bash\nupdate-notifier=false\n",
        )?;
    }

    git(target_dir, &["add", "."])?;

    let staged = cmd("git")
        .args(["diff", "--cached", "--quiet"])
        .current_dir(target_dir)
        .output()
        .with_context(|| {
            format!(
                "failed to inspect staged git changes in {}",
                target_dir.display()
            )
        })?;

    match staged.status.code() {
        Some(0) => {
            git(
                target_dir,
                &["commit", "--allow-empty", "-m", "Initial", "--quiet"],
            )?;
        }
        Some(1) => {
            git(target_dir, &["commit", "-m", "Initial", "--quiet"])?;
        }
        _ => anyhow::bail!(
            "git diff --cached --quiet failed in {} with status {}\nstdout:\n{}\nstderr:\n{}",
            target_dir.display(),
            staged.status,
            String::from_utf8_lossy(&staged.stdout),
            String::from_utf8_lossy(&staged.stderr),
        ),
    }

    Ok(())
}

/// Initializes a git repository in `target_dir` on `main`, configures the test
/// author, writes `.npmrc`, stages all files, and creates an initial commit.
pub fn setup_git(target_dir: &Path) -> Result<()> {
    init_git(target_dir, GitSetup::Standard)
}

/// Writes `package_manager` into `package.json`'s `packageManager` field,
/// committing the change if `target_dir` is a git repository.
pub fn setup_package_manager(target_dir: &Path, package_manager: &str) -> Result<()> {
    setup_package_manager_with_commit(
        target_dir,
        package_manager,
        target_dir.join(".git").exists(),
    )
}

pub(crate) fn setup_package_manager_with_commit(
    target_dir: &Path,
    package_manager: &str,
    commit: bool,
) -> Result<()> {
    let pkg_json_path = target_dir.join("package.json");
    let contents = fs::read_to_string(&pkg_json_path)
        .with_context(|| format!("read {}", pkg_json_path.display()))?;
    let mut pkg: serde_json::Value = serde_json::from_str(&contents)
        .with_context(|| format!("parse {}", pkg_json_path.display()))?;
    pkg["packageManager"] = serde_json::Value::String(package_manager.to_string());
    let new_contents = serde_json::to_string_pretty(&pkg)? + "\n";

    let normalized = new_contents.replace("\r\n", "\n");
    fs::write(&pkg_json_path, normalized)
        .with_context(|| format!("write {}", pkg_json_path.display()))?;

    if commit {
        git_commit_if_changed(
            target_dir,
            &format!("Updated package manager to {package_manager}"),
        )?;
    }

    Ok(())
}

pub(crate) fn read_package_manager_from_package_json(dir: &Path) -> Result<Option<String>> {
    let pkg_json_path = dir.join("package.json");
    let contents = fs::read_to_string(&pkg_json_path)
        .with_context(|| format!("read {}", pkg_json_path.display()))?;
    let pkg: serde_json::Value = serde_json::from_str(&contents)
        .with_context(|| format!("parse {}", pkg_json_path.display()))?;
    Ok(pkg
        .get("packageManager")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned))
}

/// Configures Corepack shims and warms the cache for `package_manager`.
///
/// The shim directory sits outside `target_dir` so Corepack shims are not
/// hashed as turbo task inputs.
pub(crate) fn setup_corepack(
    target_dir: &Path,
    package_manager: &str,
    corepack_dir: &Path,
) -> Result<()> {
    let pm_name = package_manager.split('@').next().unwrap_or(package_manager);
    if !corepack_supports(pm_name) {
        return Ok(());
    }

    fs::create_dir_all(corepack_dir)?;
    let corepack_home = corepack_home();
    fs::create_dir_all(&corepack_home)?;

    run_corepack(
        target_dir,
        &corepack_home,
        [
            OsString::from("enable"),
            OsString::from(pm_name),
            OsString::from(format!("--install-directory={}", corepack_dir.display())),
        ],
    )?;

    // Pre-download the exact PM version so subsequent invocations resolve locally
    // without triggering slow network fetches in CI.
    prepare_corepack_package_manager(target_dir, &corepack_home, package_manager)?;

    Ok(())
}

/// Reads `package.json`'s `packageManager` field in `dir` and prepares
/// Corepack shims and cache for that version, doing nothing if the field is
/// absent.
pub fn prepare_corepack_from_package_json(dir: &Path) -> Result<()> {
    let Some(pm) = read_package_manager_from_package_json(dir)? else {
        return Ok(());
    };

    let corepack_dir = corepack_dir_for_test_dir(dir)?;
    setup_corepack(dir, &pm, &corepack_dir)
}

pub(crate) fn install_deps(
    target_dir: &Path,
    package_manager: &str,
    corepack_dir: &Path,
    commit: bool,
) -> Result<()> {
    let pm_name = package_manager.split('@').next().unwrap_or(package_manager);
    let path_env = prepend_to_path(corepack_dir);

    match pm_name {
        "npm" => {
            run_cmd(target_dir, "npm", &["install", "--offline"], &path_env)?;
            normalize_lockfile_on_windows(target_dir, "package-lock.json");
        }
        "pnpm" => {
            run_cmd(target_dir, "pnpm", &["install"], &path_env)?;
            normalize_lockfile_on_windows(target_dir, "pnpm-lock.yaml");
        }
        "yarn" => {
            let cache = target_dir.join(".yarn-cache");
            run_cmd(
                target_dir,
                "yarn",
                &[
                    "install",
                    "--prefer-offline",
                    "--frozen-lockfile",
                    &format!("--cache-folder={}", cache.display()),
                ],
                &path_env,
            )?;

            let mut gitignore =
                fs::read_to_string(target_dir.join(".gitignore")).unwrap_or_default();
            if !gitignore.contains(".yarn-cache") {
                gitignore.push_str(".yarn-cache\n");
                fs::write(target_dir.join(".gitignore"), gitignore)?;
            }

            normalize_lockfile_on_windows(target_dir, "yarn.lock");
        }
        "bun" => {
            run_cmd(target_dir, "bun", &["install"], &path_env)?;
        }
        other => anyhow::bail!("unsupported package manager: {other}"),
    }

    if commit {
        git(target_dir, &["add", "."])?;
        git_commit_if_changed(target_dir, "Install dependencies")?;
    }

    Ok(())
}

fn run_cmd(dir: &Path, program: &str, args: &[&str], path_env: &str) -> Result<()> {
    let output = cmd_with_path(program, path_env)
        .args(args)
        .current_dir(dir)
        .env("COREPACK_HOME", corepack_home())
        .env("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|e| anyhow::anyhow!("failed to run `{program}`: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "{} {:?} failed with {}:\n{}",
            program,
            args,
            output.status,
            stderr
        );
    }
    Ok(())
}

fn corepack_supports(pm_name: &str) -> bool {
    matches!(pm_name, "npm" | "yarn" | "pnpm" | "berry")
}

/// Returns the sibling `<name>-corepack` shim directory path for `target_dir`.
pub fn corepack_dir_for_test_dir(target_dir: &Path) -> Result<PathBuf> {
    let name = target_dir
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("target_dir has no file name: {}", target_dir.display()))?
        .to_string_lossy();
    Ok(target_dir.with_file_name(format!("{name}-corepack")))
}

/// Returns the shared per-checkout `COREPACK_HOME` cache directory under the
/// system temporary directory.
pub fn corepack_home() -> PathBuf {
    let fixtures = fixtures_dir().unwrap_or_else(|_| {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../turborepo-tests/integration/fixtures")
    });
    std::env::temp_dir().join(format!(
        "turborepo-test-corepack-{:x}",
        stable_hash(fixtures.as_os_str().as_encoded_bytes())
    ))
}

/// Returns the current `PATH` with `dir` prepended using the platform
/// separator.
pub fn prepend_to_path(dir: &Path) -> String {
    let current = std::env::var("PATH").unwrap_or_default();
    let sep = if cfg!(windows) { ";" } else { ":" };
    format!("{}{sep}{current}", dir.display())
}

fn run_corepack<I, S>(dir: &Path, corepack_home: &Path, args: I) -> Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_os_string())
        .collect::<Vec<_>>();
    let output = cmd("corepack")
        .args(&args)
        .current_dir(dir)
        .env("COREPACK_HOME", corepack_home)
        .env("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|e| anyhow::anyhow!("failed to run corepack {args:?}: {e}"))?;

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "corepack {:?} failed with {}:\n{}{}",
            args,
            output.status,
            stdout,
            stderr
        );
    }

    Ok(())
}

fn prepare_corepack_package_manager(
    dir: &Path,
    corepack_home: &Path,
    package_manager: &str,
) -> Result<()> {
    let marker = corepack_home
        .join("prepared")
        .join(safe_filename(package_manager));
    if marker.exists() {
        return Ok(());
    }

    with_corepack_prepare_lock(corepack_home, || {
        if marker.exists() {
            return Ok(());
        }

        run_corepack(
            dir,
            corepack_home,
            ["prepare", package_manager, "--activate"],
        )?;
        if let Some(parent) = marker.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(marker, b"")?;

        Ok(())
    })
}

fn with_corepack_prepare_lock<F>(corepack_home: &Path, f: F) -> Result<()>
where
    F: FnOnce() -> Result<()>,
{
    const LOCK_TIMEOUT: Duration = Duration::from_secs(120);
    const STALE_LOCK_AGE: Duration = Duration::from_secs(300);

    let lock_dir = corepack_home.join("prepare.lock");
    let start = Instant::now();
    loop {
        match fs::create_dir(&lock_dir) {
            Ok(()) => break,
            Err(e) => {
                let lock_exists = e.kind() == ErrorKind::AlreadyExists;
                // Windows can report access denied while another test process removes
                // the directory lock. Treat it as contention and retry.
                let access_denied_during_lock_transition =
                    cfg!(windows) && e.kind() == ErrorKind::PermissionDenied;
                if !lock_exists && !access_denied_during_lock_transition {
                    return Err(e.into());
                }

                if lock_exists && is_stale_lock(&lock_dir, STALE_LOCK_AGE) {
                    let _ = fs::remove_dir_all(&lock_dir);
                    continue;
                }
                if start.elapsed() > LOCK_TIMEOUT {
                    anyhow::bail!(
                        "timed out waiting for Corepack prepare lock: {} ({e})",
                        lock_dir.display(),
                    );
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    }

    struct LockGuard(PathBuf);
    impl Drop for LockGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let _guard = LockGuard(lock_dir);
    f()
}

fn is_stale_lock(lock_dir: &Path, stale_after: Duration) -> bool {
    fs::metadata(lock_dir)
        .and_then(|metadata| metadata.modified())
        .and_then(|modified| modified.elapsed().map_err(std::io::Error::other))
        .map(|age| age > stale_after)
        .unwrap_or(false)
}

fn safe_filename(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn stable_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Populates `target_dir` from `fixture`, sets its package manager, and
/// optionally installs dependencies, matching the integration test setup.
pub fn setup_integration_test(
    target_dir: &Path,
    fixture: &str,
    package_manager: &str,
    install: bool,
) -> Result<()> {
    crate::TestRepo::builder()
        .fixture(fixture)
        .package_manager(package_manager)
        .install_deps(install)
        .build_in(target_dir)
}

/// The tool store turbo locates under `home` when `XDG_DATA_HOME` is
/// `xdg_data_home`, or unset, as integration tests run the binary. Windows
/// locates it through the shell, not `HOME`; tests there set
/// `TURBO_TOOL_STORE` instead.
#[cfg(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))
))]
pub fn user_tool_store(home: &Path, xdg_data_home: Option<&Path>) -> PathBuf {
    let data = xdg_data_home.map_or_else(|| home.join(".local/share"), Path::to_owned);
    data.join("turborepo").join("tools")
}

/// Installs `tools` for `root` into `store` exactly as setup publishes them,
/// without downloads, and returns what the repository's record names.
/// `selection` is a `--no-lock` clone's recorded selection.
#[allow(clippy::expect_used)]
pub fn install_tools(
    root: &Path,
    store: &Path,
    tools: Vec<turborepo_tool_install::Tool>,
    selection: Option<&[u8]>,
    stage: impl FnMut(&turborepo_tool_install::Tool, &Path) -> Result<(), turborepo_tool_install::Error>,
) -> crate::RecordedInstallation {
    turborepo_cli::test_support::install_tools_for_tests(
        root,
        Some(store),
        tools,
        selection,
        stage,
    )
    .expect("install fixture tools");
    installed(root, store).expect("recorded installation")
}

/// What `root`'s setup record in `store` names, if anything.
#[allow(clippy::expect_used)]
pub fn installed(root: &Path, store: &Path) -> Option<crate::RecordedInstallation> {
    turborepo_cli::test_support::recorded_installation_for_tests(root, store)
        .expect("read the recorded installation")
}

/// A Windows arm64 host, read from the system environment, which x64
/// emulation does not rewrite (unlike this process's PROCESSOR_ARCHITECTURE).
/// Independent of turbo's own host probe.
pub fn windows_arm64_host() -> bool {
    let Some(root) = std::env::var_os("SystemRoot") else {
        return false;
    };
    std::process::Command::new(Path::new(&root).join(r"System32\reg.exe"))
        .args([
            "query",
            r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
            "/v",
            "PROCESSOR_ARCHITECTURE",
        ])
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains("ARM64"))
}

// Resolve via PATH (including PATHEXT on Windows) because `Command::new` on
// Windows does not search PATHEXT for `.cmd` shims such as `npm.cmd`.
fn cmd(program: &str) -> Command {
    match which::which(program) {
        Ok(path) => Command::new(path),
        Err(_) => Command::new(program),
    }
}

fn cmd_with_path(program: &str, path_env: &str) -> Command {
    match which::which_in(program, Some(path_env), ".") {
        Ok(path) => {
            let mut c = Command::new(path);
            c.env("PATH", path_env);
            c
        }
        Err(_) => {
            let mut c = Command::new(program);
            c.env("PATH", path_env);
            c
        }
    }
}

fn normalize_lockfile_on_windows(_dir: &Path, _filename: &str) {
    #[cfg(windows)]
    {
        let path = _dir.join(_filename);
        if let Ok(contents) = fs::read_to_string(&path) {
            let normalized = contents.replace("\r\n", "\n");
            let _ = fs::write(&path, normalized);
        }
    }
}
