#![allow(clippy::unwrap_used)]

use std::{os::unix::fs::PermissionsExt, path::Path, process::Command};

use turborepo_run::ManagedEnvironment;
use turborepo_setup::{
    host_tools::{self, HostToolConfig, HostToolSet},
    uv::UvArtifact,
};

use super::*;
use crate::commands::{
    exec,
    managed::{ManagedTools, context},
    setup::authorization::{Authorization, Error as AuthorizationError},
};

fn write_stub(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    let stub = tempfile::Builder::new()
        .prefix(name)
        .tempfile_in(dir)
        .unwrap()
        .into_temp_path();
    fs::write(&stub, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    stub.persist(&path).unwrap();
    path
}

fn run_host_setup(
    f: &Fixture,
    origin: &str,
    flags: &[&str],
    host_config: HostToolConfig,
) -> Result<(i32, String), Error> {
    let args = f.args(flags);
    let cwd = f.owned.root().join("apps/web/src");
    let mut stdout = String::new();
    let code = crate::cli::dispatch_setup(&args, |args, setup_args| {
        let (code, out) = run_with_host_tools(
            args,
            setup_args,
            Some(f.transports(origin)),
            host_config.clone(),
            f.git.clone(),
            || Ok(f.owned.policy_at(&cwd)?),
        )?;
        stdout = out;
        Ok(code)
    })
    .unwrap()?;
    Ok((code, stdout))
}

fn host_platform() -> (&'static str, &'static str) {
    match provision::platform().unwrap() {
        turborepo_setup::lock::Platform::MacosArm64 => ("macos-arm64", "darwin-arm64"),
        turborepo_setup::lock::Platform::MacosX64 => ("macos-x64", "darwin-x64"),
        turborepo_setup::lock::Platform::LinuxX64Gnu => ("linux-x64-gnu", "linux-x64"),
        _ => ("linux-arm64-gnu", "linux-arm64"),
    }
}

#[test]
fn host_node_with_managed_pnpm_skips_node_download_wires_shims_and_tracks_cache_identity() {
    let f = Fixture::new();
    let root = f.owned.root();
    let host_bin = tempfile::tempdir().unwrap();
    // Host provides a security-patched Node on the same major (24.9.1 vs locked
    // 24.0.0).
    let host_node = write_stub(
        host_bin.path(),
        "node",
        r#"if [ "$1" = "--version" ]; then echo "v24.9.1"; exit 0; fi
echo "host-node-ran:$*"
"#,
    );

    // Loopback server fails the test if Node is ever requested; only pnpm may be
    // fetched.
    let server = LoopbackServer::node_pnpm(
        f.node_path.clone(),
        f.node.clone(),
        f.pnpm.clone(),
        false,
        |request| {
            assert!(
                !request.contains("/dist/"),
                "host-provided Node must never be downloaded: {request}"
            );
        },
    )
    .unwrap();

    let host_config = HostToolConfig::with_path(
        HostToolSet::parse("node").unwrap(),
        Some(host_bin.path().as_os_str().to_owned()),
    );

    // --plan reports host node without touching the store or downloading.
    let discovery = root::Discovery::capture(
        &f.args(&["--plan", "--frozen", "--tools-only"]),
        f.git.clone(),
    )
    .unwrap();
    let snapshot = Snapshot::capture_with(root, Ecosystems::default()).unwrap();
    let session = turborepo_setup::SetupSession::new();
    let plan_text = plan::report_with_host(
        &discovery,
        snapshot,
        &SetupRequest {
            mode: Mode::Plan,
            lock: LockMode::Frozen,
            force: false,
            offline: false,
            tools_only: true,
            update_lock: false,
        },
        &host_config,
        &dependencies::Dependencies::tools_only(),
        Some(f.transports(server.origin())),
        || Ok(f.owned.policy_at(&root.join("apps/web/src"))?),
        &|_| {},
        &session,
    )
    .unwrap();
    assert!(
        plan_text.contains("node 24.9.1: reuse (host; turbo.lock 24.0.0)"),
        "{plan_text}"
    );
    assert!(
        plan_text.contains(&format!("Host: {}", host_node.display())),
        "{plan_text}"
    );
    assert!(plan_text.contains("pnpm 10.0.0: install"), "{plan_text}");
    assert_eq!(server.hits(), 0);

    // Provision: Node is NOT downloaded; pnpm IS downloaded and wired to host Node.
    let (code, stdout) = run_host_setup(&f, server.origin(), FROZEN, host_config.clone()).unwrap();
    assert_eq!(code, 0);
    assert!(
        stdout.contains("Host") && stdout.contains("node 24.9.1"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Installed") && stdout.contains("pnpm 10.0.0"),
        "{stdout}"
    );
    assert_eq!(server.hits(), 2); // Only pnpm metadata + pnpm tarball; 0 Node hits!

    // Trust record records kind: "host", executable path, and probed version.
    let installed = recorded_installation_for_tests(root, f.owned.home())
        .unwrap()
        .unwrap();
    let record: Value = serde_json::from_slice(&installed.record).unwrap();
    assert_eq!(record["host_tools"]["node"]["kind"], json!("host"));
    assert_eq!(
        record["host_tools"]["node"]["executable"],
        json!(host_node.to_str().unwrap())
    );
    assert_eq!(record["host_tools"]["node"]["version"], json!("24.9.1"));
    // No store tree exists for host node; store tree DOES exist for managed pnpm.
    assert!(!installed.trees.contains_key("node"));
    assert!(installed.trees.contains_key("pnpm"));

    // `.turbo/bin` exposes host node AND managed pnpm dispatching through host
    // node!
    let node_out = Command::new(installed.bin.join("node"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(node_out.status.success());
    assert_eq!(String::from_utf8_lossy(&node_out.stdout).trim(), "v24.9.1");

    let pnpm_out = Command::new(installed.bin.join("pnpm"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(pnpm_out.status.success());
    let pnpm_stdout = String::from_utf8_lossy(&pnpm_out.stdout);
    assert!(pnpm_stdout.starts_with("host-node-ran:"), "{pnpm_stdout}");
    assert!(
        pnpm_stdout.contains("bin/pnpm.cjs --version"),
        "{pnpm_stdout}"
    );

    // `turbo run` / `turbo exec` authorization succeeds, includes `host-tools`
    // in peer capability requirements, and renders `--print-env` cleanly.
    let managed_tools = ManagedTools::inspect_tools(
        root,
        &root.join("turbo.json"),
        None,
        true,
        Some(f.owned.home()),
        &crate::Env::capture(),
        context,
    )
    .unwrap()
    .unwrap();
    let (overrides, bin_path) = managed_tools.activation().unwrap();
    let json_env = exec::render(crate::cli::PrintEnv::Json, &overrides, &bin_path).unwrap();
    let env_map: Value = serde_json::from_str(&json_env).unwrap();
    assert!(
        env_map["PATH"]
            .as_str()
            .unwrap()
            .starts_with(installed.bin.to_str().unwrap())
    );
    let managed_run = ManagedTools::inspect(
        root,
        &root.join("turbo.json"),
        true,
        Some(f.owned.home()),
        context,
    )
    .unwrap()
    .unwrap();
    assert!(managed_run.snapshot().has_host_tools());
    let fp_24_9_1 = managed_run.cache_identity().to_owned();

    // `turbo setup --check` passes both with and without host_config.
    let (code, _) = run_host_setup(
        &f,
        server.origin(),
        &["--check", "--tools-only"],
        host_config.clone(),
    )
    .unwrap();
    assert_eq!(code, 0);
    let (code, _) = run_host_setup(
        &f,
        server.origin(),
        &["--check", "--tools-only"],
        HostToolConfig::default(),
    )
    .unwrap();
    assert_eq!(code, 0);

    // Container runtime patch (24.9.1 -> 24.10.0) without re-running setup:
    // both `turbo run`/`turbo exec` authorization AND `turbo setup --check` fail
    // closed!
    write_stub(
        host_bin.path(),
        "node",
        r#"if [ "$1" = "--version" ]; then echo "v24.10.0"; exit 0; fi
echo "host-node-ran:$*"
"#,
    );
    assert!(
        ManagedTools::inspect(
            root,
            &root.join("turbo.json"),
            true,
            Some(f.owned.home()),
            context,
        )
        .is_err()
    );
    assert!(managed_run.revalidate().is_err());
    assert!(matches!(
        run_host_setup(
            &f,
            server.origin(),
            &["--check", "--tools-only"],
            host_config.clone(),
        ),
        Err(Error::HostTools(host_tools::Error::RecordedDrifted { .. }))
    ));
    assert!(matches!(
        run_host_setup(
            &f,
            server.origin(),
            &["--check", "--tools-only"],
            HostToolConfig::default(),
        ),
        Err(Error::HostTools(host_tools::Error::RecordedDrifted { .. }))
    ));

    // Re-running `turbo setup` with patched host Node 24.10.0 succeeds with 0
    // downloads (managed pnpm is reused from TURBO_TOOL_STORE) and produces a
    // distinct ExecutionSnapshot cache fingerprint!
    let (code, _) = run_host_setup(&f, server.origin(), FROZEN, host_config.clone()).unwrap();
    assert_eq!(code, 0);
    assert_eq!(server.hits(), 2); // Still 0 additional downloads!
    let managed_run_patched = ManagedTools::inspect(
        root,
        &root.join("turbo.json"),
        true,
        Some(f.owned.home()),
        context,
    )
    .unwrap()
    .unwrap();
    assert_ne!(managed_run_patched.cache_identity(), fp_24_9_1);

    // Removing the host binary fails closed on both authorization and --check.
    fs::remove_file(&host_node).unwrap();
    assert!(managed_run_patched.revalidate().is_err());
    assert!(matches!(
        run_host_setup(
            &f,
            server.origin(),
            &["--check", "--tools-only"],
            HostToolConfig::default(),
        ),
        Err(Error::HostTools(host_tools::Error::RecordedMissing { .. }))
    ));
}

#[test]
fn unavailable_host_node_provisions_and_authorizes_the_locked_runtime() {
    for version in [None, Some("v22.14.0"), Some("v24.1.0")] {
        let mut f = Fixture::new();
        f.declare(json!({
            "packageManager": "pnpm@10.0.0",
            "engines": { "node": "24.0.0" }
        }));
        let upstream = Upstream::new(&f, false, None);
        let bin = tempfile::tempdir().unwrap();
        if let Some(version) = version {
            write_stub(bin.path(), "node", &format!("echo {version}"));
        }
        let config = HostToolConfig::with_path(
            HostToolSet::parse("node").unwrap(),
            Some(bin.path().as_os_str().to_owned()),
        );
        let (code, _) = run_host_setup(&f, upstream.origin(), FROZEN, config.clone()).unwrap();
        assert_eq!(code, 0);
        let installed = recorded_installation_for_tests(f.owned.root(), f.owned.home())
            .unwrap()
            .unwrap();
        assert!(installed.trees.contains_key("node"));
        let record: Value = serde_json::from_slice(&installed.record).unwrap();
        assert!(record.get("host_tools").is_none());
        run_host_setup(
            &f,
            upstream.origin(),
            &["--check", "--tools-only"],
            config.clone(),
        )
        .unwrap();
        // A compatible Node appearing later must not change the installed selection.
        write_stub(bin.path(), "node", "echo v24.0.0");
        run_host_setup(
            &f,
            upstream.origin(),
            &["--check", "--tools-only"],
            config.clone(),
        )
        .unwrap();
        Authorization::inspect_with_host_env(
            f.owned.root(),
            Some(f.owned.home()),
            context().unwrap(),
            Ecosystems::default(),
            config.requested,
        )
        .unwrap();
    }
}

#[test]
fn offline_setup_adopts_a_newly_requested_host_without_downloading() {
    let f = Fixture::new();
    let upstream = Upstream::new(&f, false, None);
    f.install(&upstream);
    let hits = upstream.hits();
    let bin = tempfile::tempdir().unwrap();
    let node = write_stub(bin.path(), "node", "echo v24.9.1");
    let config = HostToolConfig::with_path(
        HostToolSet::parse("node").unwrap(),
        Some(bin.path().as_os_str().to_owned()),
    );
    let flags = &["--offline", "--tools-only"];
    run_host_setup(&f, upstream.origin(), flags, config.clone()).unwrap();
    let installed = recorded_installation_for_tests(f.owned.root(), f.owned.home())
        .unwrap()
        .unwrap();
    let record: Value = serde_json::from_slice(&installed.record).unwrap();
    assert_eq!(record["host_tools"]["node"]["executable"], json!(node));
    assert!(!installed.trees.contains_key("node"));
    assert!(installed.trees.contains_key("pnpm"));
    let before = checks::snapshot(f.owned.root().parent().unwrap());
    run_host_setup(&f, upstream.origin(), flags, config).unwrap();
    assert_eq!(before, checks::snapshot(f.owned.root().parent().unwrap()));
    assert_eq!(upstream.hits(), hits);
}

#[test]
fn missing_host_does_not_bypass_offline_mode() {
    let f = Fixture::new();
    let upstream = Upstream::new(&f, false, None);
    let bin = tempfile::tempdir().unwrap();
    let result = run_host_setup(
        &f,
        upstream.origin(),
        &["--offline", "--tools-only"],
        HostToolConfig::with_path(
            HostToolSet::parse("node").unwrap(),
            Some(bin.path().as_os_str().to_owned()),
        ),
    );
    assert!(matches!(result, Err(Error::OfflineMissing(_))));
    assert_eq!(upstream.hits(), 0);
}

#[test]
fn host_python_with_managed_uv_wires_uv_env_without_downloading_python() {
    let owned = OwnedSetupFixture::new().unwrap();
    owned.fake_git().unwrap();
    let root = owned.root();
    fs::create_dir_all(root.join("apps/web/src")).unwrap();
    fs::write(
        root.join("turbo.json"),
        r#"{"futureFlags":{"experimentalSetup":true,"experimentalPythonWorkspaces":true}}"#,
    )
    .unwrap();
    fs::write(root.join(".python-version"), "3.12.7\n").unwrap();
    fs::write(
        root.join("pyproject.toml"),
        "[project]\nname = \"app\"\nversion = \"0.1.0\"\nrequires-python = \
         \">=3.12.5\"\n[tool.uv]\nrequired-version = \"==0.13.0\"\n[tool.uv.workspace]\nmembers = \
         []\n",
    )
    .unwrap();

    let platform = provision::platform().unwrap();
    let (platform_spelling, _) = host_platform();
    let uv_official = UvArtifact::for_platform(&semver::Version::new(0, 13, 0), platform).unwrap();
    let uv_bytes = archive(
        &format!("uv-{}", uv_official.target()),
        &[
            (
                "uv",
                concat!(
                    "#!/bin/sh\n",
                    "echo \"uv:$UV_PYTHON|$UV_PYTHON_DOWNLOADS|$UV_PYTHON_PREFERENCE|$UV_PYTHON_INSTALL_DIR\"\n",
                ),
            ),
            ("uvx", "#!/bin/sh\nexit 0\n"),
        ],
    );
    let uv_sha = format!("{:x}", Sha256::digest(&uv_bytes));
    let uv_artifact = uv_official.lock_artifact(uv_sha);

    let lock = json!({
        "schemaVersion": 0,
        "tools": {
            "python": {
                "adapter": "python",
                "version": "3.12.7",
                "declarations": [{"file": ".python-version", "request": "3.12.7"}],
                "installation": {"kind": "managed", "artifacts": {platform_spelling: {"distribution": {
                    "url": "https://github.com/astral-sh/python-build-standalone/releases/download/20250101/cpython-3.12.7+20250101-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz",
                    "sha256": "b".repeat(64),
                    "format": "tar-gz",
                    "rootPrefix": "python",
                    "destination": "cpython-3.12.7-linux-x86_64-gnu",
                    "executables": {"python": "bin/python3", "python3": "bin/python3"}
                }}}}
            },
            "uv": {
                "adapter": "uv",
                "version": "0.13.0",
                "declarations": [{"file": "pyproject.toml", "field": "tool.uv.required-version", "request": "==0.13.0"}],
                "installation": {"kind": "managed", "artifacts": {platform_spelling: {"distribution": uv_artifact}}}
            }
        }
    });
    fs::write(root.join("turbo.lock"), lock.to_string()).unwrap();

    // Server ONLY serves uv; any request for python-build-standalone would 404.
    let server = LoopbackServer::new(
        vec![(
            format!(
                "/github/uv/releases/download/0.13.0/{}",
                uv_official.filename()
            ),
            uv_bytes,
        )],
        |_| {},
    )
    .unwrap();

    let host_bin = tempfile::tempdir().unwrap();
    let host_python = write_stub(host_bin.path(), "python3", "echo 'Python 3.12.9'");
    let host_config = HostToolConfig::with_path(
        HostToolSet::parse("python").unwrap(),
        Some(host_bin.path().as_os_str().to_owned()),
    );

    let f = Fixture {
        owned,
        git: FakeGit::shared(),
        lock,
        node: Vec::new(),
        pnpm: Vec::new(),
        node_path: String::new(),
    };

    let (code, stdout) = run_host_setup(&f, server.origin(), FROZEN, host_config.clone()).unwrap();
    assert_eq!(code, 0);
    assert!(
        stdout.contains("Host") && stdout.contains("python 3.12.9"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Installed") && stdout.contains("uv 0.13.0"),
        "{stdout}"
    );
    assert_eq!(server.hits(), 1); // Only uv archive; 0 Python downloads!

    // Managed activation wires UV_PYTHON -> host python, UV_PYTHON_DOWNLOADS=never,
    // UV_PYTHON_PREFERENCE=only-system, and no UV_PYTHON_INSTALL_DIR.
    let (overrides, bin) = run_overrides(&f.owned).unwrap();
    assert_eq!(
        overrides.get("UV_PYTHON").map(String::as_str),
        host_python.to_str()
    );
    assert_eq!(
        overrides.get("UV_PYTHON_DOWNLOADS").map(String::as_str),
        Some("never")
    );
    assert_eq!(
        overrides.get("UV_PYTHON_PREFERENCE").map(String::as_str),
        Some("only-system")
    );
    assert!(!overrides.contains_key("UV_PYTHON_INSTALL_DIR"));

    // Executing the managed `uv` launcher itself supplies the exact host-Python env
    // vars.
    let uv_out = Command::new(bin.join("uv")).env_clear().output().unwrap();
    assert!(uv_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&uv_out.stdout).trim(),
        format!("uv:{}|never|only-system|", host_python.display())
    );

    // `--check` passes and catches drift if host Python changes version.
    assert_eq!(
        run_host_setup(
            &f,
            server.origin(),
            &["--check", "--tools-only"],
            host_config.clone()
        )
        .unwrap()
        .0,
        0
    );
    write_stub(host_bin.path(), "python3", "echo 'Python 3.12.10'");
    assert!(matches!(
        run_host_setup(
            &f,
            server.origin(),
            &["--check", "--tools-only"],
            host_config
        ),
        Err(Error::HostTools(host_tools::Error::RecordedDrifted { .. }))
    ));
}

#[test]
fn host_go_sets_gotoolchain_local_without_goroot_and_validates_minimum() {
    let owned = OwnedSetupFixture::new().unwrap();
    owned.fake_git().unwrap();
    let root = owned.root();
    fs::create_dir_all(root.join("apps/web/src")).unwrap();
    fs::write(
        root.join("turbo.json"),
        r#"{"futureFlags":{"experimentalSetup":true,"experimentalGoWorkspaces":true}}"#,
    )
    .unwrap();
    fs::write(root.join("go.mod"), "module example.com/app\n\ngo 1.23.2\n").unwrap();

    let (platform_spelling, _) = host_platform();
    let go_target = match provision::platform().unwrap() {
        turborepo_setup::lock::Platform::MacosArm64 => "darwin-arm64",
        turborepo_setup::lock::Platform::MacosX64 => "darwin-amd64",
        turborepo_setup::lock::Platform::LinuxX64Gnu => "linux-amd64",
        _ => "linux-arm64",
    };
    let lock = json!({
        "schemaVersion": 0,
        "tools": {
            "go": {
                "adapter": "go",
                "version": "1.23.4",
                "declarations": [{"file": "go.mod", "field": "go", "request": "1.23.2"}],
                "installation": {"kind": "managed", "artifacts": {platform_spelling: {"distribution": {
                    "url": format!("https://go.dev/dl/go1.23.4.{go_target}.tar.gz"),
                    "sha256": "c".repeat(64),
                    "format": "tar-gz",
                    "rootPrefix": "go",
                    "executables": {"go": "bin/go", "gofmt": "bin/gofmt"}
                }}}}
            }
        }
    });
    fs::write(root.join("turbo.lock"), lock.to_string()).unwrap();

    // Empty loopback server: zero network calls allowed!
    let server = LoopbackServer::new(vec![], |_| {}).unwrap();
    let host_bin = tempfile::tempdir().unwrap();
    let host_go = write_stub(
        host_bin.path(),
        "go",
        r#"if [ "$1" = "version" ]; then echo "go version go1.23.6 linux/amd64"; exit 0; fi
echo "go:$GOTOOLCHAIN|$GOROOT"
"#,
    );
    write_stub(host_bin.path(), "gofmt", "exit 0");

    let f = Fixture {
        owned,
        git: FakeGit::shared(),
        lock,
        node: Vec::new(),
        pnpm: Vec::new(),
        node_path: String::new(),
    };
    let host_config = HostToolConfig::with_path(
        HostToolSet::parse("go").unwrap(),
        Some(host_bin.path().as_os_str().to_owned()),
    );

    let (code, stdout) = run_host_setup(&f, server.origin(), FROZEN, host_config.clone()).unwrap();
    assert_eq!(code, 0);
    assert!(
        stdout.contains("Host") && stdout.contains("go 1.23.6"),
        "{stdout}"
    );
    assert_eq!(server.hits(), 0);

    let (overrides, bin) = run_overrides(&f.owned).unwrap();
    assert_eq!(
        overrides.get("GOTOOLCHAIN").map(String::as_str),
        Some("local")
    );
    assert!(!overrides.contains_key("GOROOT"));

    // The shim itself exports GOTOOLCHAIN=local and leaves GOROOT unset.
    let go_out = Command::new(bin.join("go"))
        .arg("env")
        .env_clear()
        .output()
        .unwrap();
    assert!(go_out.status.success());
    assert_eq!(String::from_utf8_lossy(&go_out.stdout).trim(), "go:local|");

    // An explicit preference that excludes the recorded host still needs setup.
    assert!(matches!(
        Authorization::inspect_with_host_env(
            f.owned.root(),
            Some(f.owned.home()),
            context().unwrap(),
            Ecosystems {
                go: true,
                ..Ecosystems::default()
            },
            HostToolSet::parse("node").unwrap(),
        ),
        Err(AuthorizationError::HostToolsMismatch)
    ));
    let _ = host_go;
}

#[test]
fn host_rust_skips_rustup_does_not_set_rustup_toolchain_and_runs_cargo_fetch() {
    let owned = OwnedSetupFixture::new().unwrap();
    owned.fake_git().unwrap();
    let root = owned.root();
    fs::create_dir_all(root.join("apps/web/src")).unwrap();
    fs::write(
        root.join("turbo.json"),
        r#"{"futureFlags":{"experimentalSetup":true,"experimentalCargoWorkspaces":true}}"#,
    )
    .unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nrust-version = \"1.99.0\"\n",
    )
    .unwrap();
    fs::write(root.join("Cargo.lock"), "version = 3\n").unwrap();
    fs::write(
        root.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.99.0\"\nprofile = \"minimal\"\n",
    )
    .unwrap();

    let (platform_spelling, _) = host_platform();
    let triple = match provision::platform().unwrap() {
        turborepo_setup::lock::Platform::MacosArm64 => "aarch64-apple-darwin",
        turborepo_setup::lock::Platform::MacosX64 => "x86_64-apple-darwin",
        turborepo_setup::lock::Platform::LinuxX64Gnu => "x86_64-unknown-linux-gnu",
        _ => "aarch64-unknown-linux-gnu",
    };
    let rust_part = |pkg: &str, bins: Value| {
        let url =
            format!("https://static.rust-lang.org/dist/2026-10-01/{pkg}-1.99.0-{triple}.tar.gz");
        json!({
            "url": url,
            "sha256": "d".repeat(64),
            "format": "tar-gz",
            "alternates": {"tar-xz": {"url": url.replace(".tar.gz", ".tar.xz"), "sha256": "e".repeat(64)}},
            "rootPrefix": format!("{pkg}-1.99.0-{triple}/{pkg}"),
            "executables": bins
        })
    };
    let lock = json!({
        "schemaVersion": 0,
        "tools": {
            "rust": {
                "adapter": "rust",
                "version": "1.99.0",
                "options": {"profile": ["minimal"]},
                "declarations": [
                    {"file": "rust-toolchain.toml", "field": "toolchain.channel", "request": "1.99.0"},
                    {"file": "rust-toolchain.toml", "field": "toolchain.profile", "request": "minimal"}
                ],
                "installation": {"kind": "managed", "artifacts": {platform_spelling: {
                    "rustc": rust_part("rustc", json!({"rustc": "bin/rustc", "rustdoc": "bin/rustdoc"})),
                    "cargo": rust_part("cargo", json!({"cargo": "bin/cargo"}))
                }}}
            },
            "rustup": {
                "adapter": "rustup",
                "version": "1.29.1",
                "declarations": [
                    {"file": "rust-toolchain.toml"}
                ],
                "installation": {"kind": "managed", "artifacts": {platform_spelling: {"installer": {
                    "url": format!("https://static.rust-lang.org/rustup/archive/1.29.1/{triple}/rustup-init"),
                    "sha256": "f".repeat(64),
                    "format": "binary",
                    "executables": {"rustup": "rustup"}
                }}}}
            }
        }
    });
    fs::write(root.join("turbo.lock"), lock.to_string()).unwrap();

    // Empty loopback server: neither rustup nor rust may be downloaded!
    let server = LoopbackServer::new(vec![], |_| {}).unwrap();
    let host_bin = tempfile::tempdir().unwrap();
    let cargo_log = host_bin.path().join("cargo-fetch.log");
    write_stub(
        host_bin.path(),
        "rustc",
        "echo 'rustc 1.99.1 (abc1234 2026-10-01)'",
    );
    write_stub(
        host_bin.path(),
        "cargo",
        &format!(
            r#"if [ "$1" = "--version" ]; then echo "cargo 1.99.1 (abc1234 2026-10-01)"; exit 0; fi
printf '%s|%s|%s\n' "$*" "${{RUSTUP_TOOLCHAIN:-unset}}" "${{RUSTUP_HOME:-unset}}" >> '{}'
"#,
            cargo_log.display()
        ),
    );

    let f = Fixture {
        owned,
        git: FakeGit::shared(),
        lock,
        node: Vec::new(),
        pnpm: Vec::new(),
        node_path: String::new(),
    };
    let host_config = HostToolConfig::with_path(
        HostToolSet::parse("rust").unwrap(),
        Some(host_bin.path().as_os_str().to_owned()),
    );

    // Run full `turbo setup --frozen` (including `cargo fetch --locked` dependency
    // step!).
    let (code, stdout) =
        run_host_setup(&f, server.origin(), &["--frozen"], host_config.clone()).unwrap();
    assert_eq!(code, 0);
    assert!(
        stdout.contains("Host") && stdout.contains("rust 1.99.1"),
        "{stdout}"
    );
    assert_eq!(server.hits(), 0); // Neither rustup nor rust was downloaded!

    // Verify `cargo fetch --locked` ran with host cargo and WITHOUT pointing
    // RUSTUP_TOOLCHAIN or RUSTUP_HOME at an uninstalled managed toolchain/store!
    let logged = fs::read_to_string(&cargo_log).unwrap();
    assert!(logged.starts_with("fetch --locked|"), "{logged}");
    assert!(!logged.contains("1.99.0"), "{logged}");
    assert!(
        !logged.contains(f.owned.home().to_str().unwrap()),
        "{logged}"
    );

    // Verify managed activation sets CARGO_HOME and does NOT set RUSTUP_TOOLCHAIN
    // or RUSTUP_HOME.
    let (overrides, _) = run_overrides(&f.owned).unwrap();
    assert!(overrides.contains_key("CARGO_HOME"));
    assert!(!overrides.contains_key("RUSTUP_TOOLCHAIN"));
    assert!(!overrides.contains_key("RUSTUP_HOME"));

    // Verify `--plan` reports host rust and skipped rustup.
    let discovery = root::Discovery::capture(
        &f.args(&["--plan", "--frozen", "--tools-only"]),
        f.git.clone(),
    )
    .unwrap();
    let snapshot = Snapshot::capture_with(
        f.owned.root(),
        Ecosystems {
            rust: true,
            ..Default::default()
        },
    )
    .unwrap();
    let session = turborepo_setup::SetupSession::new();
    let plan_text = plan::report_with_host(
        &discovery,
        snapshot,
        &SetupRequest {
            mode: Mode::Plan,
            lock: LockMode::Frozen,
            force: false,
            offline: false,
            tools_only: true,
            update_lock: false,
        },
        &host_config,
        &dependencies::Dependencies::tools_only(),
        Some(f.transports(server.origin())),
        || Ok(f.owned.policy_at(&f.owned.root().join("apps/web/src"))?),
        &|_| {},
        &session,
    )
    .unwrap();
    assert!(
        plan_text.contains("rust 1.99.1: reuse (host; turbo.lock 1.99.0)"),
        "{plan_text}"
    );
    assert!(
        plan_text.contains("rustup 1.29.1: skipped (host rust)"),
        "{plan_text}"
    );

    // `--check --tools-only` passes without requiring managed rustup in the store.
    assert_eq!(
        run_host_setup(
            &f,
            server.origin(),
            &["--check", "--tools-only"],
            host_config
        )
        .unwrap()
        .0,
        0
    );
}
