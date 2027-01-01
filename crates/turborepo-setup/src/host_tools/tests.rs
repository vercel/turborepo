#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{fs, path::Path};

use super::*;

#[test]
fn parses_comma_separated_host_tools_trimming_whitespace_and_ignoring_empty() {
    assert_eq!(HostToolSet::parse("").unwrap(), HostToolSet::empty());
    assert_eq!(HostToolSet::parse(" , , ").unwrap(), HostToolSet::empty());
    let parsed = HostToolSet::parse(" node , python, ,go , rust , node ").unwrap();
    assert!(parsed.contains(HostTool::Node));
    assert!(parsed.contains(HostTool::Python));
    assert!(parsed.contains(HostTool::Go));
    assert!(parsed.contains(HostTool::Rust));
    assert_eq!(parsed.iter().count(), 4);
}

#[test]
fn rejects_unknown_or_unsupported_host_tool_ids_fail_fast() {
    for invalid in ["pnpm", "yarn", "bun", "uv", "Node", "ruby", "node,foo"] {
        let err = HostToolSet::parse(invalid).unwrap_err();
        assert!(
            matches!(err, Error::UnknownTool { .. }),
            "{invalid}: {err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains(HOST_TOOLS_ENV), "{msg}");
        assert!(msg.contains("node, python, go, rust"), "{msg}");
    }
}

#[test]
fn version_parsers_handle_real_tool_outputs() {
    assert_eq!(
        parse_node_version("v22.14.0\n"),
        Some(Version::new(22, 14, 0))
    );
    assert_eq!(parse_node_version("20.18.1"), Some(Version::new(20, 18, 1)));
    assert_eq!(parse_node_version("not-a-version"), None);

    assert_eq!(
        parse_python_version("Python 3.12.8\n"),
        Some(Version::new(3, 12, 8))
    );
    assert_eq!(
        parse_python_version("Python 3.13.1+\n"),
        Some(Version::new(3, 13, 1))
    );
    assert_eq!(parse_python_version("PyPy 7.3"), None);

    assert_eq!(
        parse_go_version("go version go1.23.6 linux/amd64\n"),
        GoVersion::parse("1.23.6")
    );
    assert_eq!(
        parse_go_version("go version go1.24.0-X:boringcrypto darwin/arm64\n"),
        GoVersion::parse("1.24.0")
    );
    assert_eq!(parse_go_version("go version devel"), None);

    let stable = parse_rustc_version("rustc 1.85.1 (4eb161250 2025-03-15)\n").unwrap();
    assert_eq!(stable.version, Version::new(1, 85, 1));
    assert_eq!(stable.date.as_deref(), Some("2025-03-15"));
    assert_eq!(stable.display_version(), "1.85.1");

    let nightly = parse_rustc_version("rustc 1.86.0-nightly (abc1234 2025-01-15)\n").unwrap();
    assert_eq!(nightly.version.to_string(), "1.86.0-nightly");
    assert_eq!(nightly.date.as_deref(), Some("2025-01-15"));
    assert_eq!(nightly.display_version(), "1.86.0-nightly+2025-01-15");

    assert_eq!(
        parse_cargo_msrv(b"[package]\nname = \"a\"\nrust-version = \"1.85\"\n"),
        Some(Version::new(1, 85, 0))
    );
    assert_eq!(
        parse_cargo_msrv(b"[workspace.package]\nrust-version = \"1.84.1\"\n"),
        Some(Version::new(1, 84, 1))
    );
}

#[cfg(unix)]
fn write_stub(dir: &Path, name: &str, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join(name);
    // Write to a sibling and rename it into place. Writing the executable
    // directly leaves a short window where a fork in another test inherits
    // the write descriptor, and executing that stub then fails with ETXTBSY.
    let stub = tempfile::Builder::new()
        .prefix(name)
        .tempfile_in(dir)
        .unwrap()
        .into_temp_path();
    fs::write(&stub, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    stub.persist(&path).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn probes_pin_toolchain_selection_and_forbid_downloads() {
    let bin = tempfile::tempdir().unwrap();
    let go_env = bin.path().join("go-env");
    let go = write_stub(
        bin.path(),
        "go",
        &format!(
            "echo \"$GOTOOLCHAIN\" > '{}'\necho 'go version go1.23.6 linux/amd64'",
            go_env.display()
        ),
    );
    let rust_env = bin.path().join("rust-env");
    let _rustc = write_stub(
        bin.path(),
        "rustc",
        &format!(
            "echo \"$RUSTUP_AUTO_INSTALL\" > '{}'\necho 'rustc 1.85.1 (4eb161250 2025-03-15)'",
            rust_env.display()
        ),
    );
    let cargo_env = bin.path().join("cargo-env");
    let _cargo = write_stub(
        bin.path(),
        "cargo",
        &format!(
            "echo \"$RUSTUP_AUTO_INSTALL\" > '{}'\necho 'cargo 1.85.1 (abc 2025-03-15)'",
            cargo_env.display()
        ),
    );

    probe_go_version(&go).unwrap();
    probe_rust(Some(bin.path().as_os_str()), &[]).unwrap();

    assert_eq!(fs::read_to_string(go_env).unwrap().trim(), "local");
    assert_eq!(fs::read_to_string(rust_env).unwrap().trim(), "0");
    assert_eq!(fs::read_to_string(cargo_env).unwrap().trim(), "0");
}

#[test]
fn rust_commit_dates_do_not_identify_dated_toolchains() {
    let version = Version::parse("1.98.0-nightly+2026-07-03").unwrap();
    assert!(matches_rust_prerelease(&version, "nightly", None));
    assert!(!matches_rust_prerelease(
        &version,
        "nightly",
        Some("2026-07-03")
    ));
}

#[cfg(unix)]
#[test]
fn dated_rust_channels_follow_the_probed_compiler_not_its_commit_date() {
    use crate::{lock, rust_metadata::tests::fixture, rust_resolution};

    for (name, pre) in [("nightly", "nightly"), ("beta", "beta.2")] {
        let repo = tempfile::tempdir().unwrap();
        let channel = format!("{name}-2026-07-03");
        fs::write(repo.path().join("rust-toolchain"), &channel).unwrap();
        let sources = Snapshot::capture_with(
            repo.path(),
            lock::Ecosystems {
                rust: true,
                ..Default::default()
            },
        )
        .unwrap();
        let manifest = fixture(&format!("1.98.0-{pre}"), "2026-07-03");
        let tool = rust_resolution::resolve(
            &sources.rust_toolchain().unwrap().unwrap(),
            manifest.as_bytes(),
        )
        .unwrap();
        let lock = Lock::new(lock::Document {
            schema_version: lock::SCHEMA_VERSION,
            tools: BTreeMap::from([("rust".into(), tool)]),
        })
        .unwrap();
        let bin = repo.path();
        write_stub(bin, "cargo", "echo 'cargo 1.98.0'");
        write_stub(
            bin,
            "rustup",
            &format!("echo '{channel}-x86_64-unknown-linux-gnu'"),
        );
        let probe = |selected: &str, release: &str| {
            write_stub(
                bin,
                "rustc",
                &format!(
                    r#"
                test "$RUSTUP_AUTO_INSTALL" = 0 || exit 1
                case "$*" in
                    --version*) echo 'rustc 1.98.0-{release} (c397dae80 2026-07-02)'
                                echo 'host: x86_64-unknown-linux-gnu' ;;
                    '--print sysroot') echo '/rustup/toolchains/{selected}-x86_64-unknown-linux-gnu' ;;
                    *) exit 1 ;;
                esac"#
                ),
            );
            probe_rust(Some(bin.as_os_str()), &[]).unwrap()
        };
        let record = probe(&channel, pre);
        validate_rust(&record, &sources, &lock).unwrap();
        verify_recorded(HostTool::Rust, &record).unwrap();
        let wrong_date = probe(&format!("{name}-2026-07-04"), pre);
        assert!(matches!(
            verify_recorded(HostTool::Rust, &record),
            Err(Error::RecordedDrifted { .. })
        ));
        for wrong in [
            wrong_date,
            probe(name, pre),
            probe(&channel, "dev"),
            probe(&format!("{channel}-other-host"), pre),
            probe("custom", &format!("{pre}+{channel}")),
        ] {
            assert!(matches!(
                validate_rust(&wrong, &sources, &lock),
                Err(Error::Incompatible { .. })
            ));
        }
    }
}

struct HostFixture {
    _repo: tempfile::TempDir,
    sources: Snapshot,
    lock: Lock,
}

impl HostFixture {
    fn new(bundled_npm: bool) -> Self {
        let repo = tempfile::tempdir().unwrap();
        fs::write(
            repo.path().join("package.json"),
            r#"{"engines":{"node":">=22.10.0"}}"#,
        )
        .unwrap();
        if bundled_npm {
            fs::write(repo.path().join(".python-version"), "3.12.7\n").unwrap();
        }
        fs::write(
            repo.path().join("pyproject.toml"),
            "[project]\nname = \"app\"\nrequires-python = \">=3.12.8\"\n",
        )
        .unwrap();
        fs::write(
            repo.path().join("go.mod"),
            "module example.com/app\n\ngo 1.23.2\n",
        )
        .unwrap();
        fs::write(
            repo.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.85.0\"\n",
        )
        .unwrap();
        fs::write(
            repo.path().join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nrust-version = \"1.85.0\"\n",
        )
        .unwrap();

        let (node_options, node_execs, python_version, python_decl) = if bundled_npm {
            (
                serde_json::json!({"bundled-npm": ["10.9.2"]}),
                serde_json::json!({"node": "bin/node", "npm": "bin/npm", "npx": "bin/npx"}),
                "3.12.7",
                serde_json::json!([{"file": ".python-version", "request": "3.12.7"}]),
            )
        } else {
            (
                serde_json::json!({}),
                serde_json::json!({"node": "bin/node"}),
                "3.12.8",
                serde_json::json!([{"file": "pyproject.toml", "field": "project.requires-python", "request": ">=3.12.8"}]),
            )
        };

        let mut tools = serde_json::json!({
            "node": {
                "adapter": "node",
                "version": "22.12.0",
                "options": node_options,
                "declarations": [{"file": "package.json", "field": "engines.node", "request": ">=22.10.0"}],
                "installation": {"kind": "managed", "artifacts": {"linux-x64-gnu": {"distribution": {
                    "url": "https://nodejs.org/dist/v22.12.0/node-v22.12.0-linux-x64.tar.gz",
                    "sha256": "a".repeat(64),
                    "format": "tar-gz",
                    "rootPrefix": "node-v22.12.0-linux-x64",
                    "executables": node_execs
                }}}}
            },
            "python": {
                "adapter": "python",
                "version": python_version,
                "declarations": python_decl,
                "installation": {"kind": "managed", "artifacts": {"linux-x64-gnu": {"distribution": {
                    "url": format!("https://github.com/astral-sh/python-build-standalone/releases/download/20250101/cpython-{python_version}.tar.gz"),
                    "sha256": "b".repeat(64),
                    "format": "tar-gz",
                    "rootPrefix": "python",
                    "destination": format!("cpython-{python_version}-linux-x86_64-gnu"),
                    "executables": {"python": "bin/python3", "python3": "bin/python3"}
                }}}}
            },
            "go": {
                "adapter": "go",
                "version": "1.23.4",
                "declarations": [{"file": "go.mod", "field": "go", "request": "1.23.2"}],
                "installation": {"kind": "managed", "artifacts": {"linux-x64-gnu": {"distribution": {
                    "url": "https://go.dev/dl/go1.23.4.linux-amd64.tar.gz",
                    "sha256": "c".repeat(64),
                    "format": "tar-gz",
                    "rootPrefix": "go",
                    "executables": {"go": "bin/go", "gofmt": "bin/gofmt"}
                }}}}
            },
            "rust": {
                "adapter": "rust",
                "version": "1.85.0",
                "options": {"profile": ["default"]},
                "declarations": [{"file": "rust-toolchain.toml", "field": "toolchain.channel", "request": "1.85.0"}],
                "installation": {"kind": "managed", "artifacts": {"linux-x64-gnu": {"rustc": {
                    "url": "https://static.rust-lang.org/dist/rustc-1.85.0-x86_64-unknown-linux-gnu.tar.gz",
                    "sha256": "d".repeat(64),
                    "format": "tar-gz",
                    "rootPrefix": "rustc-1.85.0-x86_64-unknown-linux-gnu/rustc",
                    "executables": {"rustc": "bin/rustc"}
                }}}}
            }
        });
        if bundled_npm {
            tools["npm"] = serde_json::json!({
                "adapter": "npm",
                "version": "10.9.2",
                "declarations": [{"file": "package.json", "field": "packageManager", "request": "npm@10.9.2"}],
                "installation": {"kind": "bundled", "owner": "node"}
            });
        }

        let lock_json = serde_json::json!({ "schemaVersion": 0, "tools": tools });
        let lock = Lock::parse(&serde_json::to_vec(&lock_json).unwrap()).unwrap();
        let sources = Snapshot::capture_with(
            repo.path(),
            crate::lock::Ecosystems {
                rust: true,
                python: true,
                go: true,
            },
        )
        .unwrap();
        Self {
            _repo: repo,
            sources,
            lock,
        }
    }

    fn without_tool(&self, id: &str) -> Lock {
        let mut doc = crate::lock::Document {
            schema_version: crate::lock::SCHEMA_VERSION,
            tools: self.lock.tools().clone(),
        };
        doc.tools.remove(id);
        doc.tools.retain(
            |_, tool| !matches!(&tool.installation, Installation::Bundled { owner } if owner == id),
        );
        Lock::new(doc).unwrap()
    }
}

fn synthetic_record(name: &str, version: &str, bundled_npm: Option<&str>) -> HostToolRecord {
    let executable = PathBuf::from(format!("/host/bin/{name}"));
    let mut executables = BTreeMap::from([(name.to_owned(), executable.clone())]);
    if bundled_npm.is_some() {
        executables.insert("npm".into(), PathBuf::from("/host/bin/npm"));
    }
    HostToolRecord {
        kind: HostKind::Host,
        executable,
        version: version.into(),
        bundled_npm_version: bundled_npm.map(str::to_owned),
        executables,
    }
}

#[test]
fn compatibility_matrix_covers_declared_pins_and_availability() {
    #[derive(Clone, Copy, Debug)]
    enum Outcome {
        Compatible,
        Incompatible,
        MissingBundledNpm,
        BundledNpmMismatch,
        Inactive,
    }

    let fixture = HostFixture::new(true);
    let cases = [
        (
            HostTool::Node,
            "22.14.0",
            Some("10.9.2"),
            true,
            Outcome::Compatible,
        ),
        (
            HostTool::Node,
            "20.18.0",
            Some("10.9.2"),
            true,
            Outcome::Incompatible,
        ),
        (
            HostTool::Node,
            "22.9.0",
            Some("10.9.2"),
            true,
            Outcome::Incompatible,
        ),
        (
            HostTool::Node,
            "22.14.0",
            None,
            true,
            Outcome::MissingBundledNpm,
        ),
        (
            HostTool::Node,
            "22.14.0",
            Some("10.9.3"),
            true,
            Outcome::BundledNpmMismatch,
        ),
        (
            HostTool::Node,
            "22.14.0",
            Some("10.9.2"),
            false,
            Outcome::Inactive,
        ),
        (HostTool::Python, "3.12.9", None, true, Outcome::Compatible),
        (
            HostTool::Python,
            "3.12.7",
            None,
            true,
            Outcome::Incompatible,
        ),
        (
            HostTool::Python,
            "3.13.0",
            None,
            true,
            Outcome::Incompatible,
        ),
        (
            HostTool::Python,
            "3.12.9-rc.1",
            None,
            true,
            Outcome::Incompatible,
        ),
        (HostTool::Python, "3.12.9", None, false, Outcome::Inactive),
        (HostTool::Go, "1.23.6", None, true, Outcome::Compatible),
        (HostTool::Go, "1.23.1", None, true, Outcome::Incompatible),
        (HostTool::Go, "1.24.0", None, true, Outcome::Incompatible),
        (HostTool::Go, "1.23.6", None, false, Outcome::Inactive),
        (HostTool::Rust, "1.85.1", None, true, Outcome::Compatible),
        (HostTool::Rust, "1.84.0", None, true, Outcome::Incompatible),
        (HostTool::Rust, "1.86.0", None, true, Outcome::Incompatible),
        (
            HostTool::Rust,
            "1.85.1-nightly",
            None,
            true,
            Outcome::Incompatible,
        ),
        (HostTool::Rust, "1.85.1", None, false, Outcome::Inactive),
    ];

    for (tool, version, bundled_npm, active, expected) in cases {
        let lock = if active {
            fixture.lock.clone()
        } else {
            fixture.without_tool(tool.id())
        };
        let record = synthetic_record(tool.id(), version, bundled_npm);
        let host_tools = HostTools::from_map(BTreeMap::from([(tool.id().into(), record)])).unwrap();
        let result = host_tools.validate_for_lock(&fixture.sources, &lock);
        match (expected, result) {
            (Outcome::Compatible, Ok(())) => {}
            (Outcome::Incompatible, Err(Error::Incompatible { tool: actual, .. }))
                if actual == tool => {}
            (Outcome::MissingBundledNpm, Err(Error::MissingBundledNpm { .. })) => {}
            (Outcome::BundledNpmMismatch, Err(Error::BundledNpmMismatch { .. })) => {}
            (Outcome::Inactive, Err(Error::InactiveTool { tool: actual })) if actual == tool => {}
            (expected, actual) => {
                panic!(
                    "{tool} {version} (npm={bundled_npm:?}, active={active}): expected \
                     {expected:?}, got {actual:?}"
                );
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn path_precedence_and_exclusions_prefer_caller_order_and_siblings() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let managed_bin = root.path().join("repo/.turbo/bin");
    let store_root = root.path().join("store");
    let store_nested = store_root.join("envs/abc/bin");
    let symlink_to_store = root.path().join("store-link");
    let non_exec_dir = root.path().join("non-exec");
    let first_host = root.path().join("host-first");
    let second_host = root.path().join("host-second");
    for dir in [
        &managed_bin,
        &store_nested,
        &non_exec_dir,
        &first_host,
        &second_host,
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    symlink(&store_nested, &symlink_to_store).unwrap();

    write_stub(&managed_bin, "node", "echo v99.0.0");
    write_stub(&store_nested, "node", "echo v99.0.0");
    fs::write(non_exec_dir.join("node"), "#!/bin/sh\necho v18.0.0\n").unwrap();
    let first_node = write_stub(&first_host, "node", "echo v22.14.0");
    let second_node = write_stub(&second_host, "node", "echo v22.12.0");

    let path = std::env::join_paths([
        PathBuf::new(),
        managed_bin.clone(),
        store_nested.clone(),
        symlink_to_store.clone(),
        non_exec_dir.clone(),
        first_host.clone(),
        second_host.clone(),
    ])
    .unwrap();
    let excludes = [managed_bin.clone(), store_root.clone()];

    assert_eq!(
        find_on_path(&["node"], Some(&path), &excludes),
        Some(first_node.clone())
    );
    let reversed = std::env::join_paths([&second_host, &first_host]).unwrap();
    assert_eq!(
        find_on_path(&["node"], Some(&reversed), &excludes),
        Some(second_node.clone())
    );

    let py_fallback = write_stub(&first_host, "python", "echo 'Python 3.12.8'");
    let py3 = write_stub(&second_host, "python3", "echo 'Python 3.12.9'");
    assert_eq!(
        find_on_path(&["python3", "python"], Some(&path), &excludes),
        Some(py3)
    );
    fs::remove_file(second_host.join("python3")).unwrap();
    assert_eq!(
        find_on_path(&["python3", "python"], Some(&path), &excludes),
        Some(py_fallback)
    );

    let first_npm = write_stub(&first_host, "npm", "echo 10.9.0");
    let second_npm = write_stub(&second_host, "npm", "echo 10.9.2");
    write_stub(&managed_bin, "gofmt", "exit 0");
    let second_gofmt = write_stub(&second_host, "gofmt", "exit 0");
    assert_eq!(
        find_sibling_or_path(&second_node, "npm", Some(&path), &excludes),
        Some(second_npm)
    );
    assert_eq!(
        find_sibling_or_path(&first_node, "npm", Some(&path), &excludes),
        Some(first_npm)
    );
    assert_eq!(
        find_sibling_or_path(&first_node, "gofmt", Some(&path), &excludes),
        Some(second_gofmt)
    );
}

#[cfg(unix)]
#[test]
fn probes_and_verifies_host_node_python_go_rust_and_detects_drift() {
    let bin = tempfile::tempdir().unwrap();
    let node = write_stub(bin.path(), "node", "echo v22.14.0");
    let npm = write_stub(bin.path(), "npm", "echo 10.9.2");
    let python = write_stub(bin.path(), "python3", "echo 'Python 3.12.9'");
    let go = write_stub(bin.path(), "go", "echo 'go version go1.23.6 linux/amd64'");
    let _gofmt = write_stub(bin.path(), "gofmt", "exit 0");
    let rustc = write_stub(
        bin.path(),
        "rustc",
        "echo 'rustc 1.85.1 (4eb161250 2025-03-15)'",
    );
    let _cargo = write_stub(bin.path(), "cargo", "echo 'cargo 1.85.1 (abc 2025-03-15)'");

    let fixture = HostFixture::new(true);
    let config = HostToolConfig::with_path(
        HostToolSet::parse("node,python,go,rust").unwrap(),
        Some(bin.path().as_os_str().to_owned()),
    );
    let probed = probe_active_for_lock(&fixture.sources, &fixture.lock, &config, &[]).unwrap();
    assert_eq!(probed.get("node").unwrap().version, "22.14.0");
    assert_eq!(probed.get("node").unwrap().executable, node);
    assert_eq!(
        probed.get("node").unwrap().bundled_npm_version.as_deref(),
        Some("10.9.2")
    );
    assert_eq!(
        probed.get("node").unwrap().executables.get("npm"),
        Some(&npm)
    );
    assert_eq!(probed.get("python").unwrap().version, "3.12.9");
    assert_eq!(probed.get("python").unwrap().executable, python);
    assert_eq!(probed.get("go").unwrap().version, "1.23.6");
    assert_eq!(probed.get("go").unwrap().executable, go);
    assert!(probed.get("go").unwrap().executables.contains_key("gofmt"));
    assert_eq!(probed.get("rust").unwrap().version, "1.85.1");
    assert_eq!(probed.get("rust").unwrap().executable, rustc);
    assert!(
        probed
            .get("rust")
            .unwrap()
            .executables
            .contains_key("cargo")
    );

    let go_tool = probed
        .get("go")
        .unwrap()
        .inventory_tool("go", Platform::LinuxX64Gnu)
        .unwrap();
    assert_eq!(
        go_tool.vars.get(&ManagedVar::Gotoolchain),
        Some(&VarValue::Word("local".into()))
    );
    assert!(!go_tool.vars.contains_key(&ManagedVar::Goroot));

    let rust_tool = probed
        .get("rust")
        .unwrap()
        .inventory_tool("rust", Platform::LinuxX64Gnu)
        .unwrap();
    assert_eq!(
        rust_tool.vars.get(&ManagedVar::CargoHome),
        Some(&VarValue::RepoCargoHome)
    );
    assert!(!rust_tool.vars.contains_key(&ManagedVar::RustupToolchain));
    assert!(!rust_tool.vars.contains_key(&ManagedVar::RustupHome));

    probed.verify_all().unwrap();

    write_stub(bin.path(), "npm", "echo 10.9.3");
    let mixed = probe_active_for_lock(&fixture.sources, &fixture.lock, &config, &[]).unwrap();
    assert!(!mixed.contains("node"));
    assert!(mixed.contains("go") && mixed.contains("python") && mixed.contains("rust"));
    assert!(matches!(
        probed.verify_all(),
        Err(Error::RecordedDrifted {
            tool: HostTool::Node,
            path,
            ..
        }) if path == npm
    ));
    write_stub(bin.path(), "npm", "echo 10.9.2");
    probed.verify_all().unwrap();

    write_stub(bin.path(), "node", "echo v22.15.0");
    assert!(matches!(
        probed.verify_all(),
        Err(Error::RecordedDrifted {
            tool: HostTool::Node,
            ..
        })
    ));

    fs::remove_file(&node).unwrap();
    assert!(matches!(
        probed.verify_all(),
        Err(Error::RecordedMissing {
            tool: HostTool::Node,
            ..
        })
    ));
}

#[cfg(unix)]
#[test]
fn incompatible_missing_and_unusable_hosts_leave_tools_managed() {
    let managed_bin = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    write_stub(managed_bin.path(), "node", "echo v22.12.0");
    write_stub(bin.path(), "node", "echo v20.18.0");
    write_stub(bin.path(), "python3", "echo 'Python 3.12.6'");
    write_stub(bin.path(), "go", "echo 'go version go1.23.1 linux/amd64'");
    write_stub(
        bin.path(),
        "rustc",
        "echo 'rustc 1.84.0 (4eb161250 2025-01-01)'",
    );
    write_stub(bin.path(), "cargo", "echo 'cargo 1.84.0 (abc 2025-01-01)'");

    let fixture = HostFixture::new(false);
    let path = std::env::join_paths([managed_bin.path(), bin.path()]).unwrap();
    let excludes = [managed_bin.path().to_path_buf()];
    let config = HostToolConfig::with_path(
        HostToolSet::parse("node,python,go,rust").unwrap(),
        Some(path),
    );
    assert!(
        probe_active_for_lock(&fixture.sources, &fixture.lock, &config, &excludes)
            .unwrap()
            .is_empty()
    );

    write_stub(bin.path(), "rustc", "exit 1");
    fs::remove_file(bin.path().join("python3")).unwrap();
    write_stub(bin.path(), "node", "echo v22.12.0");
    let lock_without_go = fixture.without_tool("go");
    let mixed =
        probe_active_for_lock(&fixture.sources, &lock_without_go, &config, &excludes).unwrap();
    assert_eq!(mixed.ids(), [HostTool::Node].into());
    assert_eq!(
        mixed.get("node").unwrap().executable,
        bin.path().join("node")
    );
}
