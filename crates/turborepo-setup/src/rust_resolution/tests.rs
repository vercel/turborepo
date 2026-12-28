#![allow(clippy::unwrap_used)]

use sha2::{Digest, Sha256};

use super::*;
use crate::{
    lock::Platform, rust_metadata::tests::fixture, source_policy::test_support::LoopbackServer,
};

fn toolchain(body: &str) -> Toolchain {
    Toolchain::parse("rust-toolchain.toml", &format!("[toolchain]\n{body}")).unwrap()
}

fn parts(tool: &Tool, platform: Platform) -> &BTreeMap<String, Artifact> {
    let Installation::Managed { artifacts } = &tool.installation else {
        panic!("managed rust");
    };
    &artifacts[&platform]
}

#[test]
fn stable_resolves_to_the_exact_release_with_default_profile_parts() {
    let manifest = fixture("1.99.0", "2026-10-01");
    let tool = resolve(&toolchain("channel = \"stable\"\n"), manifest.as_bytes()).unwrap();
    assert_eq!(
        (tool.adapter.as_str(), tool.version.as_str()),
        ("rust", "1.99.0")
    );
    assert_eq!(tool.options["profile"], ["default"]);
    assert!(!tool.options.contains_key("components"));
    assert_eq!(tool.declarations[0].request.as_deref(), Some("stable"));
    let Installation::Managed { artifacts } = &tool.installation else {
        unreachable!()
    };
    // Only hosts the manifest publishes rustc for are recorded.
    assert_eq!(
        artifacts.keys().collect::<Vec<_>>(),
        [&Platform::MacosArm64, &Platform::LinuxX64Gnu]
    );
    let linux = parts(&tool, Platform::LinuxX64Gnu);
    // rust-mingw is a profile member this host lacks, exactly as rustup skips it.
    assert_eq!(
        linux.keys().collect::<Vec<_>>(),
        ["cargo", "clippy-preview", "rust-std", "rustc"]
    );
    let std = &linux["rust-std"];
    assert_eq!(
        std.root_prefix.as_deref(),
        Some("rust-std-1.99.0-x86_64-unknown-linux-gnu/rust-std-x86_64-unknown-linux-gnu")
    );
    assert!(std.executables.is_empty() && std.format == Format::TarGz);
    // rustup downloads the xz copy, so the lock pins it beside the gzip one.
    let xz = &std.alternates[&AlternateFormat::TarXz];
    assert_eq!(
        (std.alternates.len(), xz.url.as_str()),
        (1, std.url.replace(".tar.gz", ".tar.xz").as_str())
    );
    assert_eq!(xz.sha256, format!("{:x}", Sha256::digest(&xz.url)));
    let clippy = &parts(&tool, Platform::MacosArm64)["clippy-preview"];
    assert_eq!(
        clippy.root_prefix.as_deref(),
        Some("clippy-1.99.0-aarch64-apple-darwin/clippy-preview")
    );
    assert_eq!(clippy.executables["cargo-clippy"], "bin/cargo-clippy");
    assert_eq!(linux["rustc"].executables["rustdoc"], "bin/rustdoc");
}

#[test]
fn release_and_dated_requests_must_match_the_manifest() {
    let stable = fixture("1.99.0", "2026-10-01");
    for channel in ["1.99", "1.99.0"] {
        let tool = resolve(
            &toolchain(&format!("channel = \"{channel}\"\n")),
            stable.as_bytes(),
        );
        assert_eq!(tool.unwrap().version, "1.99.0");
    }
    let nightly = fixture("1.101.0-nightly", "2026-10-11");
    for (channel, manifest) in [
        ("1.98", &stable),
        ("1.9", &stable),
        ("1.99.1", &stable),
        ("nightly", &stable),
        ("stable", &nightly),
        ("beta", &nightly),
        ("nightly-2026-10-10", &nightly),
    ] {
        let toolchain = toolchain(&format!("channel = \"{channel}\"\n"));
        assert!(
            matches!(
                resolve(&toolchain, manifest.as_bytes()),
                Err(Error::Channel)
            ),
            "{channel}"
        );
    }
    for channel in ["nightly", "nightly-2026-10-11"] {
        let toolchain = toolchain(&format!("channel = \"{channel}\"\n"));
        let tool = resolve(&toolchain, nightly.as_bytes()).unwrap();
        assert_eq!(tool.version, "nightly-2026-10-11");
        let rustc = &parts(&tool, Platform::LinuxX64Gnu)["rustc"];
        assert_eq!(
            rustc.root_prefix.as_deref(),
            Some("rustc-nightly-x86_64-unknown-linux-gnu/rustc")
        );
    }
}

#[test]
fn components_renames_and_targets_extend_every_recorded_host() {
    let manifest = fixture("1.99.0", "2026-10-01");
    let tool = resolve(
        &toolchain(
            "channel = \"stable\"\nprofile = \"minimal\"\ncomponents = [\"rust-src\", \
             \"clippy\"]\ntargets = [\"wasm32-unknown-unknown\", \"x86_64-unknown-linux-gnu\"]\n",
        ),
        manifest.as_bytes(),
    )
    .unwrap();
    assert_eq!(tool.options["profile"], ["minimal"]);
    assert_eq!(tool.options["components"], ["clippy", "rust-src"]);
    assert_eq!(
        tool.options["targets"],
        ["wasm32-unknown-unknown", "x86_64-unknown-linux-gnu"]
    );
    for host in [Platform::LinuxX64Gnu, Platform::MacosArm64] {
        let parts = parts(&tool, host);
        let wasm = &parts["rust-std-wasm32-unknown-unknown"];
        assert_eq!(
            wasm.root_prefix.as_deref(),
            Some("rust-std-1.99.0-wasm32-unknown-unknown/rust-std-wasm32-unknown-unknown")
        );
        assert_eq!(
            parts["rust-src"].root_prefix.as_deref(),
            Some("rust-src-1.99.0/rust-src")
        );
        assert!(parts.contains_key("clippy-preview"));
    }
    // The macOS host also cross-targets Linux; Linux's own std is its host part.
    assert!(parts(&tool, Platform::MacosArm64).contains_key("rust-std-x86_64-unknown-linux-gnu"));
    assert_eq!(parts(&tool, Platform::LinuxX64Gnu).len(), 6);
}

#[test]
fn unpublished_components_and_targets_are_named() {
    let manifest = fixture("1.99.0", "2026-10-01");
    for (body, missing) in [
        ("components = [\"miri\"]\n", "miri"),
        (
            "targets = [\"riscv64gc-unknown-none-elf\"]\n",
            "riscv64gc-unknown-none-elf",
        ),
    ] {
        let toolchain = toolchain(&format!("channel = \"stable\"\n{body}"));
        assert!(matches!(
            resolve(&toolchain, manifest.as_bytes()),
            Err(Error::Unavailable(name)) if name == missing
        ));
    }
    assert!(matches!(
        resolve(
            &toolchain("channel = \"stable\"\n"),
            b"manifest-version = \"2\""
        ),
        Err(Error::Metadata(_))
    ));
}

#[tokio::test]
async fn official_resolution_reads_only_the_requested_channel_manifest() {
    let manifest = fixture("1.101.0-nightly", "2026-10-11");
    let path = "/dist/2026-10-11/channel-rust-nightly.toml";
    let server = LoopbackServer::new([(path.into(), manifest.into_bytes())], |_| {}).unwrap();
    let transport = RustupTransport::loopback_http_for_tests(server.origin()).unwrap();
    let tool = resolve_official(&transport, &toolchain("channel = \"nightly-2026-10-11\"\n"))
        .await
        .unwrap();
    assert_eq!(tool.version, "nightly-2026-10-11");
    assert_eq!(server.requests(), [path]);
}

mod lock_updates {
    use std::{fs, path::Path};

    use super::*;
    use crate::lock::{
        Ecosystems, Snapshot,
        reconcile::{self, Mode},
    };

    fn upstream(stable: &str) -> LoopbackServer {
        let mut routes = vec![
            (
                "/rustup/release-stable.toml".to_owned(),
                b"schema-version = '1'\nversion = '1.29.1'\n".to_vec(),
            ),
            (
                "/dist/channel-rust-stable.toml".into(),
                fixture(stable, "2026-10-01").into_bytes(),
            ),
            (
                "/dist/channel-rust-1.99.0.toml".into(),
                fixture("1.99.0", "2026-10-01").into_bytes(),
            ),
        ];
        for platform in rustup::PLATFORMS {
            let url = rustup::installer_url(&semver::Version::new(1, 29, 1), platform).unwrap();
            let path = url.strip_prefix("https://static.rust-lang.org").unwrap();
            routes.push((
                format!("{path}.sha256"),
                format!("{}\n", "a".repeat(64)).into_bytes(),
            ));
        }
        LoopbackServer::new(routes, |_| {}).unwrap()
    }

    fn update(root: &Path, server: &LoopbackServer, mode: Mode) -> Lock {
        let transport = RustupTransport::loopback_http_for_tests(server.origin()).unwrap();
        let snapshot = Snapshot::capture_with(
            root,
            Ecosystems {
                rust: true,
                ..Default::default()
            },
        )
        .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        reconcile::reconcile(&snapshot, mode, false, |request| {
            let tools = runtime
                .block_on(resolve_request(&request, &transport))
                .unwrap();
            Ok(Lock::new(Document {
                schema_version: lock::SCHEMA_VERSION,
                tools,
            })?)
        })
        .unwrap()
        .lock
    }

    #[test]
    fn edits_keep_the_locked_release_until_an_explicit_refresh() {
        let root = tempfile::tempdir().unwrap();
        crate::git::fake_repository(root.path()).unwrap();
        fs::write(root.path().join(".gitignore"), "/.turbo/\n").unwrap();
        let file = root.path().join("rust-toolchain.toml");
        fs::write(
            &file,
            "[toolchain]\nchannel = \"stable\"\nprofile = \"minimal\"\n",
        )
        .unwrap();
        let created = update(root.path(), &upstream("1.99.0"), Mode::Local);
        assert_eq!(created.tools()["rust"].version, "1.99.0");
        assert_eq!(created.tools()["rustup"].version, "1.29.1");

        // A newer stable exists, but only the component edit re-resolves.
        let newer = upstream("1.100.0");
        let edited = "[toolchain]\nchannel = \"stable\"\nprofile = \"minimal\"\ncomponents = \
                      [\"rust-src\"]\n";
        fs::write(&file, edited).unwrap();
        let targeted = update(root.path(), &newer, Mode::Local);
        assert_eq!(newer.requests(), ["/dist/channel-rust-1.99.0.toml"]);
        assert_eq!(targeted.tools()["rust"].version, "1.99.0");
        assert_eq!(targeted.tools()["rust"].options["components"], ["rust-src"]);
        assert_eq!(targeted.tools()["rustup"], created.tools()["rustup"]);

        let refreshed = update(root.path(), &newer, Mode::Refresh);
        assert_eq!(refreshed.tools()["rust"].version, "1.100.0");
        assert!(
            newer
                .requests()
                .contains(&"/dist/channel-rust-stable.toml".to_owned())
        );

        // Removing the file drops both selections without any resolution.
        fs::remove_file(&file).unwrap();
        let offline = LoopbackServer::new([], |_| {}).unwrap();
        assert!(
            update(root.path(), &offline, Mode::Local)
                .tools()
                .is_empty()
        );
        assert_eq!(offline.hits(), 0);
    }

    #[test]
    fn rust_creation_and_removal_preserve_locked_uv_without_uv_traffic() {
        let root = tempfile::tempdir().unwrap();
        crate::git::fake_repository(root.path()).unwrap();
        fs::write(root.path().join(".gitignore"), "/.turbo/\n").unwrap();
        fs::write(
            root.path().join("uv.toml"),
            "required-version = '==0.13.0'\n",
        )
        .unwrap();
        let ecosystems = Ecosystems {
            rust: true,
            python: true,
            go: false,
        };
        let snapshot = Snapshot::capture_with(root.path(), ecosystems).unwrap();
        let requirement = snapshot.uv_requirement().unwrap().unwrap();
        let platform = crate::lock::Platform::LinuxX64Gnu;
        let official =
            crate::uv::UvArtifact::for_platform(&semver::Version::new(0, 13, 0), platform).unwrap();
        let uv = Tool {
            adapter: "uv".into(),
            version: "0.13.0".into(),
            declarations: vec![requirement.declaration()],
            options: BTreeMap::new(),
            installation: Installation::Managed {
                artifacts: BTreeMap::from([(
                    platform,
                    BTreeMap::from([(
                        "distribution".into(),
                        official.lock_artifact("a".repeat(64)),
                    )]),
                )]),
            },
        };
        let lock = Lock::new(Document {
            schema_version: lock::SCHEMA_VERSION,
            tools: BTreeMap::from([("uv".into(), uv.clone())]),
        })
        .unwrap();
        snapshot.commit(&lock).unwrap();
        let rust_server = upstream("1.99.0");
        let other_server = LoopbackServer::new([], |_| {}).unwrap();
        let node =
            crate::node_provision::NodeTransport::loopback_http_for_tests(other_server.origin())
                .unwrap();
        let registry = crate::registry_resolution::RegistryTransport::loopback_http_for_tests(
            other_server.origin(),
        )
        .unwrap();
        let uv_transport =
            crate::uv_resolution::UvTransport::loopback_http_for_tests(other_server.origin())
                .unwrap();
        let rustup = RustupTransport::loopback_http_for_tests(rust_server.origin()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let file = root.path().join("rust-toolchain.toml");
        fs::write(
            &file,
            "[toolchain]\nchannel = 'stable'\nprofile = 'minimal'\n",
        )
        .unwrap();
        for remove in [false, true] {
            if remove {
                fs::remove_file(&file).unwrap();
            }
            let snapshot = Snapshot::capture_with(root.path(), ecosystems).unwrap();
            let selected = reconcile::reconcile(&snapshot, Mode::Local, false, |request| {
                runtime
                    .block_on(crate::native_resolution::resolve_with_rust(
                        request,
                        crate::native_resolution::Transports {
                            node: &node,
                            registry: &registry,
                            uv: &uv_transport,
                            python:
                                &crate::python_resolution::PythonTransport::loopback_http_for_tests(
                                    other_server.origin(),
                                )
                                .unwrap(),
                            go: &crate::go_resolution::GoTransport::loopback_http_for_tests(
                                other_server.origin(),
                            )
                            .unwrap(),
                            platform,
                            store: None,
                            uv_execution: crate::native_resolution::UvExecution::Downloaded,
                        },
                        &rustup,
                    ))
                    .map_err(|error| reconcile::Error::Resolution(error.to_string()))
            })
            .unwrap()
            .lock;
            assert_eq!(selected.tools()["uv"], uv);
            assert_eq!(selected.tools().contains_key("rust"), !remove);
            assert_eq!(selected.tools().contains_key("rustup"), !remove);
            assert_eq!(other_server.hits(), 0);
        }
    }
}

#[test]
fn a_profile_listing_one_package_again_resolves_to_the_same_tool() {
    let manifest = fixture("1.99.0", "2026-10-01");
    let repeated = manifest.replace(
        "default = [\"rustc\", \"cargo\", \"rust-std\", \"clippy-preview\"]",
        &format!(
            "default = [\"rustc\", \"cargo\", \"rust-std\", \"clippy-preview\"{}]",
            ", \"rustc\"".repeat(20_000)
        ),
    );
    let request = toolchain("channel = \"stable\"\n");
    assert_eq!(
        resolve(&request, repeated.as_bytes()).unwrap(),
        resolve(&request, manifest.as_bytes()).unwrap()
    );
}

#[test]
fn a_mirror_manifest_cannot_amplify_repeats_into_url_copies() {
    // Every repeat of a profile member used to copy that package's tarball URLs
    // for each host before the duplicate was replaced, so a manifest near the
    // size limit reached terabytes of copying. Refused here, before resolution.
    let manifest = fixture("1.99.0", "2026-10-01")
        .replace(
            "minimal = [\"rustc\", \"cargo\", \"rust-std\", \"rust-mingw\"]",
            &format!(
                "minimal = [\"rustc\", \"cargo\", \"rust-std\", \"rust-mingw\"{}]",
                ", \"rustc\"".repeat(60_000)
            ),
        )
        .replace(
            "https://static.rust-lang.org/dist/2026-10-01/rustc-",
            &format!(
                "https://static.rust-lang.org/dist/2026-10-01/{}/rustc-",
                "x".repeat(300_000)
            ),
        );
    assert!(manifest.len() < rust_metadata::MAX_MANIFEST_BYTES);
    assert!(matches!(
        resolve(
            &toolchain("channel = \"stable\"\nprofile = \"minimal\"\n"),
            manifest.as_bytes()
        ),
        Err(Error::Unavailable(package)) if package == "rustc"
    ));
}
