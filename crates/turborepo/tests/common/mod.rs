#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]
#[cfg(all(
    feature = "rustls-tls",
    not(feature = "native-tls"),
    any(target_os = "linux", target_os = "macos")
))]
pub(crate) mod docs_upstream;
pub(crate) mod process;
pub(crate) mod process_launcher;
pub(crate) mod setup;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Output,
    sync::{Once, OnceLock},
};

/// A Windows arm64 host, read from the system environment, which x64
/// emulation does not rewrite (unlike this process's PROCESSOR_ARCHITECTURE).
/// Independent of turbo's own host probe.
#[allow(clippy::disallowed_methods)]
pub(crate) fn windows_arm64_host() -> bool {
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

/// Prefer the runtime env var, which cargo sets when it runs the tests. Fall
/// back to the compile-time value for a test binary that is started directly.
#[allow(clippy::disallowed_methods)]
pub(crate) fn manifest_dir() -> PathBuf {
    match std::env::var("CARGO_MANIFEST_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => PathBuf::from(env!("CARGO_MANIFEST_DIR")),
    }
}

/// A native toolchain cache for the integration tests, outside every fixture
/// workspace and its task inputs. It belongs to the process that creates it, so
/// a static keeps it alive and a process-exit hook removes it.
static GO_TOOLCHAIN_CACHE: OnceLock<tempfile::TempDir> = OnceLock::new();
static CARGO_TOOLCHAIN_CACHE: OnceLock<tempfile::TempDir> = OnceLock::new();
static TOOLCHAIN_CACHE_CLEANUP: Once = Once::new();

extern "C" fn cleanup_toolchain_caches() {
    for cache in [&GO_TOOLCHAIN_CACHE, &CARGO_TOOLCHAIN_CACHE] {
        if let Some(dir) = cache.get() {
            let _ = fs::remove_dir_all(dir.path());
        }
    }
}

fn new_toolchain_cache(toolchain: &str) -> tempfile::TempDir {
    TOOLCHAIN_CACHE_CLEANUP.call_once(|| {
        // SAFETY: The callback only reads process-lifetime statics and ignores
        // removal errors; registering it once is thread-safe.
        let registered = unsafe { libc::atexit(cleanup_toolchain_caches) };
        assert_eq!(registered, 0, "register toolchain cache cleanup");
    });
    tempfile::Builder::new()
        .prefix(&format!("turbo-integration-{toolchain}-"))
        .tempdir()
        .expect("create integration toolchain cache directory")
}

/// Go's build and module caches. `crates/turborepo` compiles its integration
/// tests into the single `cli` program, so one directory per process reaches
/// every test and nothing needs a second process. A test that needs a cache to
/// itself passes its own directory in, as the cold-cache cases do.
pub(crate) fn go_toolchain_cache_dir() -> &'static Path {
    GO_TOOLCHAIN_CACHE
        .get_or_init(|| new_toolchain_cache("go"))
        .path()
}

/// Cargo's build directory, shared on the same terms as
/// [`go_toolchain_cache_dir`].
pub(crate) fn cargo_toolchain_build_dir() -> &'static Path {
    CARGO_TOOLCHAIN_CACHE
        .get_or_init(|| new_toolchain_cache("cargo"))
        .path()
}

/// Insta filters that normalize non-deterministic parts of turbo's stdout:
/// - Path separators (backslash → forward slash for Windows)
/// - Timing lines (e.g. "Time:    1.234s" → "Time:    [TIME]")
/// - Binary name (turbo.exe → turbo on Windows)
pub(crate) fn turbo_output_filters() -> Vec<(&'static str, &'static str)> {
    vec![
        (r"\\", "/"),
        (r"Time:\s*[\.0-9]+m?s", "Time:    [TIME]"),
        (r"turbo\.exe", "turbo"),
    ]
}

/// Env keys in the test process that can carry real turbo configuration
/// into spawned turbo children — TURBO_TEAM/TURBO_TOKEN exported by CI
/// credential steps, the paired RUSTC_WRAPPER used by turbo's embedded
/// sccache, VERCEL_ARTIFACTS_* on Vercel builds, or a developer's local
/// settings. Tests assert against turbo's defaults, so every harness that
/// spawns turbo must remove these before applying its own vars;
/// per-test overrides (explicit env sets after removal) still win because
/// later ops on a key replace earlier ones.
pub(crate) fn ambient_turbo_env_keys() -> Vec<std::ffi::OsString> {
    turborepo_testkit::ambient_turbo_env_keys()
}

/// Return a pre-configured `Command` for the turbo binary with all standard
/// env var suppression applied. Callers can chain `.arg()`, `.env()`, etc.
/// before calling `.output()`.
pub(crate) fn turbo_command(test_dir: &Path) -> assert_cmd::Command {
    assert_cmd::Command::from_std(
        turborepo_testkit::turbo_command(test_dir).expect("turbo binary not found"),
    )
}

/// Run turbo with standard env var suppression. Returns the raw Output.
pub(crate) fn run_turbo(test_dir: &Path, args: &[&str]) -> Output {
    run_turbo_with_env(test_dir, args, &[])
}

/// Run turbo with standard env var suppression plus additional env overrides.
pub(crate) fn run_turbo_with_env(test_dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    turborepo_testkit::run_turbo_with_env(test_dir, args, env).expect("failed to execute turbo")
}

/// Run a git command in the given directory, failing with its output on error.
pub(crate) fn git(dir: &Path, args: &[&str]) {
    turborepo_testkit::git(dir, args).unwrap_or_else(|err| panic!("{err}"));
}

/// Commit staged changes, or do nothing when the index matches `HEAD`.
pub(crate) fn git_commit_staged_if_changed(dir: &Path, message: &str) {
    turborepo_testkit::git_commit_staged_if_changed(dir, message)
        .unwrap_or_else(|err| panic!("{err}"));
}

/// Combine stdout and stderr into a single string.
pub(crate) fn combined_output(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

/// Copy a turbo-config JSON into the test directory as `turbo.json` and commit.
pub(crate) fn replace_turbo_json(dir: &Path, config_name: &str) {
    let src = manifest_dir()
        .join("../../turborepo-tests/integration/fixtures/turbo-configs")
        .join(config_name);
    fs::copy(&src, dir.join("turbo.json"))
        .unwrap_or_else(|e| panic!("copy {} failed: {e}", src.display()));
    let normalized = fs::read_to_string(dir.join("turbo.json"))
        .unwrap()
        .replace("\r\n", "\n");
    fs::write(dir.join("turbo.json"), normalized).unwrap();
    git(
        dir,
        &[
            "commit",
            "-am",
            "replace turbo.json",
            "--quiet",
            "--allow-empty",
        ],
    );
}

/// Create a mock turbo config directory with a fake auth token.
pub(crate) fn mock_turbo_config(config_dir: &Path) {
    let turbo_dir = config_dir.join("turborepo");
    fs::create_dir_all(&turbo_dir).unwrap();
    fs::write(
        turbo_dir.join("config.json"),
        r#"{"token":"normal-user-token"}"#,
    )
    .unwrap();
}

/// Create a mock telemetry config directory with telemetry enabled.
pub(crate) fn mock_telemetry_config(config_dir: &Path) {
    let turbo_dir = config_dir.join("turborepo");
    fs::create_dir_all(&turbo_dir).unwrap();
    fs::write(
        turbo_dir.join("telemetry_config.json"),
        r#"{"telemetry_enabled":true}"#,
    )
    .unwrap();
}

/// Set up a lockfile-aware-caching test. Copies the shared base fixture then
/// overlays the package-manager-specific files (lockfile, patches,
/// package.json).
pub(crate) fn setup_lockfile_test(dir: &Path, pm_name: &str) {
    let repo_root = manifest_dir().join("../../");
    let base_fixture =
        repo_root.join("turborepo-tests/integration/fixtures/lockfile_aware_caching");
    let pm_overlay = repo_root.join(format!(
        "turborepo-tests/integration/tests/lockfile-aware-caching/{pm_name}"
    ));

    setup::copy_dir_all(&base_fixture, dir).unwrap();
    setup::copy_dir_all(&pm_overlay, dir).unwrap();

    // Pre-warm the corepack cache for the declared packageManager version so
    // that turbo's PM invocations resolve locally without network access.
    setup::prepare_corepack_from_package_json(dir);

    // Lockfile tests need a minimal git init without .npmrc or extra .gitignore
    // entries that setup::setup_git() creates, since those would appear in git
    // diffs and affect the filter results.
    git(dir, &["init", "--quiet"]);
    git(dir, &["config", "user.email", "turbo-test@example.com"]);
    git(dir, &["config", "user.name", "Turbo Test"]);

    let gitignore = dir.join(".gitignore");
    let mut gi = fs::read_to_string(&gitignore).unwrap_or_default();
    gi.push_str("\n.turbo\nnode_modules\n");
    fs::write(&gitignore, gi).unwrap();

    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "Initial", "--quiet"]);
}

/// Applies a lockfile-aware-caching fixture patch (copied into `dir` by
/// [`setup_lockfile_test`]) to `target`. The fixture patches name scratch
/// files as their destination, so the `+++` header is rewritten to `target`.
pub(crate) fn apply_lockfile_patch(dir: &Path, target: &str, patch_file: &str) {
    let patch = fs::read_to_string(dir.join(patch_file))
        .unwrap()
        .lines()
        .map(|line| {
            line.strip_prefix("+++ ")
                .map_or_else(|| line.to_string(), |_| format!("+++ {target}"))
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let rewritten = tempfile::NamedTempFile::new().unwrap();
    fs::write(rewritten.path(), patch).unwrap();
    let status = std::process::Command::new("git")
        .args(["apply", "--unsafe-paths"])
        .arg(rewritten.path())
        .current_dir(dir)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git apply {patch_file} failed");
}

/// Set up a find-turbo test fixture. Copies the fixture directory, makes
/// scripts executable on Unix, and places echo_args as turbo.exe on Windows.
pub(crate) fn setup_find_turbo(dir: &Path, fixture_name: &str) {
    let repo_root = manifest_dir().join("../../");
    let fixture_src = repo_root.join(format!(
        "turborepo-tests/integration/fixtures/find_turbo/{fixture_name}"
    ));
    setup::copy_dir_all(&fixture_src, dir).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for entry in find_files_by_name(dir, "turbo") {
            if entry.ends_with("bin/turbo") {
                fs::set_permissions(&entry, fs::Permissions::from_mode(0o755)).ok();
            }
        }
    }

    #[cfg(windows)]
    {
        let echo_args_exe = assert_cmd::cargo::cargo_bin("echo_args");
        if !echo_args_exe.exists() {
            std::process::Command::new("cargo")
                .args(["build", "--bin", "echo_args", "-p", "turbo"])
                .current_dir(manifest_dir())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .ok();
        }
        place_echo_args(dir, &echo_args_exe);

        if fixture_name == "linked" {
            setup_linked_junctions(dir);
        }
    }
}

#[cfg(unix)]
fn find_files_by_name(dir: &Path, name: &str) -> Vec<std::path::PathBuf> {
    let mut results = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                results.extend(find_files_by_name(&path, name));
            } else if path.file_name().map(|f| f == name).unwrap_or(false) {
                results.push(path);
            }
        }
    }
    results
}

#[cfg(windows)]
fn place_echo_args(dir: &Path, echo_args_exe: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                place_echo_args(&path, echo_args_exe);
            } else if path.file_name().map_or(false, |n| n == ".keep") {
                if let (Some(bin_dir), Some(platform_dir)) =
                    (path.parent(), path.parent().and_then(|p| p.parent()))
                {
                    let platform_name = platform_dir
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy();
                    let dir_name = bin_dir.file_name().unwrap_or_default().to_string_lossy();
                    if platform_name.starts_with("turbo-windows-") && dir_name == "bin" {
                        let turbo_exe = bin_dir.join("turbo.exe");
                        if !turbo_exe.exists() {
                            fs::copy(echo_args_exe, &turbo_exe).ok();
                        }
                    }
                }
            }
        }
    }
}

#[cfg(windows)]
fn setup_linked_junctions(dir: &Path) {
    let nm = dir.join("node_modules");
    let pnpm_store = nm.join(".pnpm");
    let pnpm_turbo_nm = pnpm_store.join("turbo@1.0.0").join("node_modules");

    let mkjunction = |link: &Path, target: &Path| {
        if link.is_dir() {
            fs::remove_dir_all(link).ok();
        } else {
            fs::remove_file(link).ok();
        }
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        assert!(
            status.map_or(false, |s| s.success()),
            "mklink /J failed for {} -> {}",
            link.display(),
            target.display()
        );
    };

    mkjunction(&nm.join("turbo"), &pnpm_turbo_nm.join("turbo"));

    for platform in &[
        "darwin-64",
        "darwin-arm64",
        "linux-64",
        "linux-arm64",
        "windows-64",
        "windows-arm64",
    ] {
        mkjunction(
            &pnpm_turbo_nm.join(format!("turbo-{platform}")),
            &pnpm_store
                .join(format!("turbo-{platform}@1.0.0"))
                .join("node_modules")
                .join(format!("turbo-{platform}")),
        );
    }
}

/// Set all turbo package.json versions in a find-turbo fixture.
pub(crate) fn set_find_turbo_version(dir: &Path, version: &str) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                set_find_turbo_version(&path, version);
            } else if path
                .file_name()
                .map(|f| f == "package.json")
                .unwrap_or(false)
            {
                fs::write(&path, format!("{{ \"version\": \"{version}\" }}\n")).unwrap();
            }
        }
    }
}

/// Replace all fake turbo binaries with symlinks to the given binary.
pub(crate) fn set_find_turbo_link(dir: &Path, turbo_path: &Path) {
    let target_name = if cfg!(windows) { "turbo.exe" } else { "turbo" };
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                set_find_turbo_link(&path, turbo_path);
            } else if path.file_name().map(|f| f == target_name).unwrap_or(false) && path.is_file()
            {
                fs::remove_file(&path).unwrap();
                #[cfg(unix)]
                std::os::unix::fs::symlink(turbo_path, &path).unwrap();
                #[cfg(windows)]
                std::os::windows::fs::symlink_file(turbo_path, &path).unwrap();
            }
        }
    }
}

/// Executes a command and snapshots the output as JSON.
///
/// Takes fixture, package manager, and command, and sets of arguments.
/// Creates a snapshot file for each set of arguments.
/// Note that the command must return valid JSON.
/// Defaults to skipping dependency installation; use `@install` when module
/// resolution requires `node_modules`.
#[macro_export]
macro_rules! check_json_output {
    (@with_install $install:expr, $fixture:expr, $package_manager:expr, $command:expr, $($name:expr => [$($query:expr),*$(,)?] $(; $status:expr)?,)*) => {
        {
            let repo = turborepo_testkit::TestRepo::builder()
                .fixture($fixture)
                .package_manager($package_manager)
                .install_deps($install)
                .build()?;
            $(
                let mut command = repo.turbo()?;
                command.arg($command);

                $(
                    command.arg($query);
                )*

                let output = command.output()?;

                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                let expected_status = 0 $(+ $status)?;
                assert_eq!(
                    output.status.code(),
                    Some(expected_status),
                    "turbo {} returned status {}; expected {}\nstdout:\n{}\nstderr:\n{}",
                    $command,
                    output.status,
                    expected_status,
                    stdout,
                    stderr,
                );

                let mut query_output: serde_json::Value = serde_json::from_str(&stdout)?;
                // `turbo query` embeds the CLI version as the first key. Verify
                // it, then drop it so snapshots stay stable across releases.
                if $command == "query" {
                    let object = query_output
                        .as_object_mut()
                        .expect("turbo query output should be a JSON object");
                    assert_eq!(
                        object.keys().next().map(String::as_str),
                        Some("version"),
                        "turbo query output should start with a version key:\n{}",
                        stdout,
                    );
                    let version = object.shift_remove("version").unwrap();
                    assert!(
                        version.as_str().is_some_and(|v| !v.is_empty()),
                        "version should be a non-empty string: {version}"
                    );
                }
                let test_name = format!(
                    "{}_{}_({})",
                    $fixture,
                    $name.replace(' ', "_"),
                    $package_manager
                );

                insta::with_settings!({ filters => vec![(r"\\\\", "/")]}, {
                    insta::assert_json_snapshot!(
                        format!("{}", test_name),
                        query_output
                    )
                });
            )*
        }
    };
    (@install $fixture:expr, $package_manager:expr, $command:expr, $($name:expr => [$($query:expr),*$(,)?] $(; $status:expr)?,)*) => {
        $crate::check_json_output!(@with_install true, $fixture, $package_manager, $command, $($name => [$($query),*] $(; $status)?,)*)
    };
    ($fixture:expr, $package_manager:expr, $command:expr, $($name:expr => [$($query:expr),*$(,)?] $(; $status:expr)?,)*) => {
        $crate::check_json_output!(@with_install false, $fixture, $package_manager, $command, $($name => [$($query),*] $(; $status)?,)*)
    }
}

/// Run turbo with stdout connected to a pipe whose reader has already gone
/// away, like `turbo ls | true`. Returns the exit status and stderr.
#[cfg(unix)]
pub(crate) fn run_turbo_with_closed_stdout(
    dir: &Path,
    args: &[&str],
) -> (std::process::ExitStatus, String) {
    run_turbo_with_closed_pipe(dir, args, true)
}

/// Run turbo with stderr connected to a pipe whose reader has already gone
/// away, like `turbo ... 2>&1 | head -1` after `head` exits. Returns the exit
/// status and stdout.
#[cfg(unix)]
pub(crate) fn run_turbo_with_closed_stderr(
    dir: &Path,
    args: &[&str],
) -> (std::process::ExitStatus, String) {
    run_turbo_with_closed_pipe(dir, args, false)
}

#[cfg(unix)]
fn run_turbo_with_closed_pipe(
    dir: &Path,
    args: &[&str],
    close_stdout: bool,
) -> (std::process::ExitStatus, String) {
    use std::{io::Read, process::Stdio};

    // Drop the read end before turbo starts, so every write gets EPIPE.
    let (reader, closed) = std::io::pipe().unwrap();
    drop(reader);
    let config_dir = tempfile::tempdir().unwrap();
    let mut cmd = turborepo_testkit::turbo_command(dir).expect("turbo binary not found");
    cmd.args(args)
        .env("TURBO_CONFIG_DIR_PATH", config_dir.path())
        .env("TURBO_TELEMETRY_DISABLED", "1");
    if close_stdout {
        cmd.stdout(closed).stderr(Stdio::piped());
    } else {
        cmd.stdout(Stdio::piped()).stderr(closed);
    }
    let mut child = cmd.spawn().unwrap();
    // `cmd` holds the other copy of the closed pipe's write end; close it too.
    drop(cmd);
    let mut open: Box<dyn Read> = match (child.stdout.take(), child.stderr.take()) {
        (Some(stdout), None) => Box::new(stdout),
        (None, Some(stderr)) => Box::new(stderr),
        _ => unreachable!("exactly one stream is piped"),
    };
    let mut output = String::new();
    open.read_to_string(&mut output).unwrap();
    (child.wait().unwrap(), output)
}

#[cfg(test)]
mod tests {
    use super::{cargo_toolchain_build_dir, go_toolchain_cache_dir};

    /// Every test of the program runs in one process, so each toolchain cache
    /// has to answer the same directory from any thread, and a test that asks
    /// for one first has to find it usable.
    #[test]
    fn toolchain_caches_are_shared_under_parallel_use() {
        let expected = (
            go_toolchain_cache_dir().to_path_buf(),
            cargo_toolchain_build_dir().to_path_buf(),
        );
        let observed: Vec<_> = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        (
                            go_toolchain_cache_dir().to_path_buf(),
                            cargo_toolchain_build_dir().to_path_buf(),
                        )
                    })
                })
                .collect();
            readers
                .into_iter()
                .map(|reader| reader.join().unwrap())
                .collect()
        });

        for (go, cargo) in observed {
            assert_eq!(go, expected.0, "every test shares one Go cache");
            assert_eq!(
                cargo, expected.1,
                "every test shares one Cargo build directory"
            );
            assert!(go.is_dir(), "the shared Go cache exists: {go:?}");
            assert!(
                cargo.is_dir(),
                "the shared Cargo build directory exists: {cargo:?}"
            );
        }
        assert_ne!(
            expected.0, expected.1,
            "each toolchain keeps its cache in its own directory"
        );
    }
}
