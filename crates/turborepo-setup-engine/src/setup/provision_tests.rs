#![allow(clippy::unwrap_used)]

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use turbopath::AbsoluteSystemPathBuf;
use turborepo_repository::toolchain::ToolchainId;
use turborepo_setup::{
    SetupSession,
    git::FakeGit,
    host_tools::HostToolConfig,
    lock::{Ecosystems, Platform, Snapshot, probe_native},
    source_policy::ToolDownloadPolicy,
    test_support::{LoopbackServer, OwnedSetupFixture, damage},
};
use turborepo_tool_install::UserStore;

use super::{Transports, run};
use crate::setup::{
    CatalogResolver, Error, RequestFlags, SetupRequest, check,
    dependencies::Dependencies,
    effective,
    output::{ResolvedTool, ToolReport},
    plan, provision,
    root::Discovery,
    trust, validate,
};

const ENABLED: &str = r#"{"futureFlags":{"experimentalSetup":true}}"#;
const UNSUPPORTED_SETUP: &str =
    r#"{"futureFlags":{"experimentalSetup":true},"setup":{"unknown":true}}"#;

struct NoCatalog;

impl CatalogResolver for NoCatalog {
    fn resolve(
        &self,
        snapshot: Snapshot,
        _request: &SetupRequest,
        _policy: &ToolDownloadPolicy,
        _status: &dyn Fn(Option<&str>),
    ) -> Result<(Snapshot, Vec<ResolvedTool>), Error> {
        Ok((snapshot, Vec::new()))
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Entry(PathBuf, u32, SystemTime, Vec<u8>, Option<PathBuf>);

fn snapshot(root: &Path) -> Vec<Entry> {
    fn visit(path: &Path, files: &mut Vec<Entry>) {
        use std::os::unix::fs::MetadataExt;

        let metadata = fs::symlink_metadata(path).unwrap();
        files.push(Entry(
            path.to_owned(),
            metadata.mode(),
            metadata.modified().unwrap(),
            if metadata.is_file() {
                fs::read(path).unwrap()
            } else {
                Vec::new()
            },
            if metadata.file_type().is_symlink() {
                Some(fs::read_link(path).unwrap())
            } else {
                None
            },
        ));
        if metadata.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                visit(&entry.unwrap().path(), files);
            }
        }
    }

    let mut files = Vec::new();
    visit(root, &mut files);
    files.sort();
    files
}

fn archive(root: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (path, body) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, format!("{root}/{path}"), *body)
            .unwrap();
    }
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(&tar.into_inner().unwrap()).unwrap();
    gzip.finish().unwrap()
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

struct Fixture {
    owned: OwnedSetupFixture,
    git: Arc<FakeGit>,
    selector: &'static str,
    node_path: String,
    node: Vec<u8>,
    pnpm: Vec<u8>,
    lock: Value,
}

impl Fixture {
    fn new() -> Self {
        let owned = OwnedSetupFixture::new().unwrap();
        owned.fake_git().unwrap();
        let root = owned.root();
        fs::write(root.join("turbo.json"), ENABLED).unwrap();
        fs::write(root.join(".nvmrc"), "24.0.0\n").unwrap();
        fs::write(
            root.join("package.json"),
            r#"{"name":"fixture","packageManager":"pnpm@10.0.0","scripts":{"build":"touch task-ran"}}"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("apps/web/src")).unwrap();
        let (_platform, selector, spelling) = match provision::platform().unwrap() {
            Platform::MacosArm64 => (Platform::MacosArm64, "macos-arm64", "darwin-arm64"),
            Platform::MacosX64 => (Platform::MacosX64, "macos-x64", "darwin-x64"),
            Platform::LinuxX64Gnu => (Platform::LinuxX64Gnu, "linux-x64-gnu", "linux-x64"),
            Platform::LinuxArm64Gnu => (Platform::LinuxArm64Gnu, "linux-arm64-gnu", "linux-arm64"),
            _ => unreachable!("provision tests run on POSIX hosts"),
        };
        let prefix = format!("node-v24.0.0-{spelling}");
        let node_path = format!("/dist/v24.0.0/{prefix}.tar.gz");
        let node = archive(
            &prefix,
            &[
                ("bin/node", b"#!/bin/sh\ntouch probe-ran\nexit 91\n"),
                ("resource", b"node resource"),
            ],
        );
        let pnpm = archive(
            "package",
            &[
                (
                    "package.json",
                    br#"{"name":"pnpm","version":"10.0.0","bin":{"pnpm":"bin/pnpm.cjs","pnpx":"bin/pnpx.cjs"},"scripts":{"install":"touch hook-ran"}}"#,
                ),
                ("bin/pnpm.cjs", b"throw new Error('must not run');"),
                ("bin/pnpx.cjs", b"throw new Error('must not run');"),
                ("dist/resource", b"pnpm resource"),
            ],
        );
        let lock = json!({"schemaVersion":0,"tools":{
            "node":{"adapter":"node","version":"24.0.0","declarations":[{"file":".nvmrc","request":"24.0.0"}],
                "installation":{"kind":"managed","artifacts":{selector:{"distribution":{
                    "url":format!("https://nodejs.org{node_path}"),"sha256":sha256(&node),
                    "format":"tar-gz","rootPrefix":prefix,"executables":{"node":"bin/node"}
                }}}}},
            "pnpm":{"adapter":"pnpm","version":"10.0.0","declarations":[{"file":"package.json","field":"/packageManager","request":"pnpm@10.0.0"}],
                "installation":{"kind":"managed","artifacts":{"any":{"package":{
                    "url":"https://registry.npmjs.org/pnpm/-/pnpm-10.0.0.tgz","sha256":sha256(&pnpm),
                    "format":"tar-gz","rootPrefix":"package","executables":{"pnpm":"bin/pnpm.cjs","pnpx":"bin/pnpx.cjs"}
                }}}}}
        }});
        fs::write(root.join("turbo.lock"), lock.to_string()).unwrap();
        Self {
            owned,
            git: FakeGit::shared(),
            selector,
            node_path,
            node,
            pnpm,
            lock,
        }
    }

    fn save_lock(&self) {
        fs::write(self.owned.root().join("turbo.lock"), self.lock.to_string()).unwrap();
    }

    fn declare(&mut self, package: Value) {
        fs::write(self.owned.root().join("package.json"), package.to_string()).unwrap();
        for (id, declarations) in probe_native(self.owned.root()).unwrap() {
            self.lock["tools"][id]["declarations"] = serde_json::to_value(declarations).unwrap();
        }
        self.save_lock();
    }

    fn discovery(&self) -> Discovery {
        let invocation = AbsoluteSystemPathBuf::try_from(self.owned.root()).unwrap();
        Discovery::capture_at(Some("apps/web/src"), None, &invocation, self.git.clone()).unwrap()
    }

    fn sources(&self) -> Snapshot {
        Snapshot::capture_with(self.owned.root(), Ecosystems::default()).unwrap()
    }

    fn sources_with(&self, ecosystems: Ecosystems) -> Snapshot {
        Snapshot::capture_with(self.owned.root(), ecosystems).unwrap()
    }

    fn policy(&self) -> Result<ToolDownloadPolicy, Error> {
        Ok(self
            .owned
            .policy_at(&self.owned.root().join("apps/web/src"))?)
    }

    fn transports(&self, origin: &str) -> Transports {
        use turborepo_setup::{
            bun_provision::BunTransport, go_resolution::GoTransport, node_provision::NodeTransport,
            pnpm_provision::PnpmTransport, python_resolution::PythonTransport,
            registry_resolution::RegistryTransport, rustup_provision::RustupTransport,
            uv_resolution::UvTransport,
        };

        Transports {
            tool_store: Some(self.owned.home().to_owned()),
            node: NodeTransport::loopback_http_for_tests(origin).unwrap(),
            pnpm: PnpmTransport::loopback_http_for_tests(origin).unwrap(),
            registry: RegistryTransport::loopback_http_for_tests(origin).unwrap(),
            uv: UvTransport::loopback_http_for_tests(origin).unwrap(),
            rustup: RustupTransport::loopback_http_for_tests(origin).unwrap(),
            python: PythonTransport::loopback_http_for_tests(origin).unwrap(),
            catalog: None,
            artifact: None,
            go: GoTransport::loopback_http_for_tests(origin).unwrap(),
            bun: BunTransport::loopback_http_for_tests(origin).unwrap(),
        }
    }

    fn upstream(&self, corrupt: bool, drift: Option<(PathBuf, String)>) -> LoopbackServer {
        LoopbackServer::node_pnpm(
            self.node_path.clone(),
            self.node.clone(),
            self.pnpm.clone(),
            corrupt,
            move |request| {
                if request == "/pnpm/-/pnpm-10.0.0.tgz"
                    && let Some((path, body)) = &drift
                {
                    fs::write(path, body).unwrap();
                }
            },
        )
        .unwrap()
    }

    fn run(
        &self,
        request: &SetupRequest,
        snapshot: Snapshot,
        upstream: &LoopbackServer,
    ) -> Result<ToolReport, Error> {
        run(
            &self.discovery(),
            snapshot,
            request,
            &HostToolConfig::default(),
            Some(self.transports(upstream.origin())),
            &NoCatalog,
            || self.policy(),
            &|_| {},
            &SetupSession::new(),
        )
    }

    fn provision(
        &self,
        request: &SetupRequest,
        upstream: &LoopbackServer,
    ) -> Result<ToolReport, Error> {
        self.run(request, self.sources(), upstream)
    }

    fn check(&self) -> Result<i32, Error> {
        check::run(
            &self.discovery(),
            self.sources(),
            &HostToolConfig::default(),
            &Dependencies::tools_only(),
            Some(self.owned.home()),
            || self.policy(),
        )
    }

    fn plan_report(&self, force: bool) -> Result<String, Error> {
        plan::inspect(
            &self.discovery(),
            self.sources(),
            force,
            self.owned.home(),
            || self.policy(),
        )
    }

    fn store(&self) -> UserStore {
        trust::user_store(Some(self.owned.home()), self.owned.root()).unwrap()
    }

    fn manifest(&self) -> Option<Vec<u8>> {
        let trust = trust::TrustStore::new(&self.store(), self.owned.root()).unwrap();
        fs::read(trust.path()).ok()
    }

    fn activation(&self) -> turborepo_tool_install::Activation {
        let trust = trust::TrustStore::new(&self.store(), self.owned.root()).unwrap();
        trust.recorded().unwrap().unwrap().activation
    }

    fn tree(&self, id: &str) -> PathBuf {
        let sources = self.sources();
        let lock = sources.previous_lock().unwrap();
        let tools = provision::plans(&sources, lock).unwrap().tools();
        let tool = tools.iter().find(|tool| tool.id == id).unwrap();
        self.store().sealed_tree(tool).unwrap().unwrap()
    }

    fn trees(&self) -> usize {
        fs::read_dir(self.store().root().join("trees")).map_or(0, |entries| entries.count())
    }

    fn no_execution(&self) {
        for path in ["node_modules", "task-ran", "hook-ran", "probe-ran"] {
            assert!(!self.owned.root().join(path).exists(), "{path}");
        }
    }
}

fn request(flags: RequestFlags, ci: bool) -> SetupRequest {
    SetupRequest::new(flags, ci).unwrap()
}

fn frozen_tools_only() -> SetupRequest {
    request(
        RequestFlags {
            frozen: true,
            tools_only: true,
            ..Default::default()
        },
        false,
    )
}

fn force_tools_only() -> SetupRequest {
    request(
        RequestFlags {
            force: true,
            no_frozen: true,
            tools_only: true,
            ..Default::default()
        },
        false,
    )
}

fn offline_tools_only() -> SetupRequest {
    request(
        RequestFlags {
            offline: true,
            no_frozen: true,
            tools_only: true,
            ..Default::default()
        },
        false,
    )
}

fn offline_force_tools_only() -> SetupRequest {
    request(
        RequestFlags {
            offline: true,
            force: true,
            no_frozen: true,
            tools_only: true,
            ..Default::default()
        },
        false,
    )
}

fn error_chain(error: &Error) -> String {
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(error) = source {
        text.push_str(&error.to_string());
        source = error.source();
    }
    text
}

fn assert_eq_bytes(path: &Path, expected: &[u8]) {
    assert_eq!(fs::read(path).unwrap(), expected, "{}", path.display());
}

fn missing_node(f: &Fixture) -> String {
    format!(
        "node 24.0.0 [distribution]: https://nodejs.org{} (SHA-256 {})",
        f.node_path,
        sha256(&f.node)
    )
}

fn missing_pnpm(f: &Fixture) -> String {
    format!(
        "pnpm 10.0.0 [package]: https://registry.npmjs.org/pnpm/-/pnpm-10.0.0.tgz (SHA-256 {})",
        sha256(&f.pnpm)
    )
}

fn install(f: &Fixture) -> LoopbackServer {
    let upstream = f.upstream(false, None);
    f.provision(&frozen_tools_only(), &upstream).unwrap();
    upstream
}

#[test]
fn frozen_and_offline_validation_rejects_missing_and_stale_locks_without_effect() {
    let f = Fixture::new();
    fs::remove_file(f.owned.root().join("turbo.lock")).unwrap();
    let empty = LoopbackServer::new([], |_| {}).unwrap();
    let before = snapshot(f.owned.root().parent().unwrap());
    for (request, ci, expected) in [
        (
            frozen_tools_only(),
            false,
            "frozen mode requires turbo.lock",
        ),
        (
            request(
                RequestFlags {
                    frozen: true,
                    tools_only: true,
                    ..Default::default()
                },
                true,
            ),
            true,
            "frozen mode requires turbo.lock",
        ),
        (
            force_tools_only(),
            false,
            "locked provisioning requires turbo.lock",
        ),
        (
            offline_tools_only(),
            false,
            "offline setup requires turbo.lock",
        ),
    ] {
        let error = f.provision(&request, &empty).unwrap_err().to_string();
        assert!(error.contains(expected), "ci={ci}: {error}");
        assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
        assert_eq!(empty.hits(), 0);
        f.no_execution();
    }
    for (change, expected) in [
        (
            (".nvmrc", "24.x\n"),
            "turbo.lock declarations changed: node: .nvmrc",
        ),
        (
            ("package.json", r#"{"packageManager":"pnpm@10.1.0"}"#),
            "turbo.lock declarations changed: pnpm: package.json (/packageManager)",
        ),
    ] {
        let f = Fixture::new();
        fs::write(f.owned.root().join(change.0), change.1).unwrap();
        let before = snapshot(f.owned.root().parent().unwrap());
        let frozen = f
            .provision(&frozen_tools_only(), &empty)
            .unwrap_err()
            .to_string();
        assert!(frozen.contains(expected), "{frozen}");
        let offline = f
            .provision(&offline_tools_only(), &empty)
            .unwrap_err()
            .to_string();
        assert!(
            offline.contains(
                "offline setup cannot resolve changed tool declarations; run turbo setup \
                 --tools-only without --offline"
            ),
            "{offline}"
        );
        assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
        assert_eq!(empty.hits(), 0);
        f.no_execution();
    }
    for (removed, _added) in [(true, false), (false, true)] {
        let f = Fixture::new();
        if removed {
            fs::remove_file(f.owned.root().join(".nvmrc")).unwrap();
        } else {
            fs::write(f.owned.root().join(".node-version"), "24.0.0\n").unwrap();
        }
        let before = snapshot(f.owned.root().parent().unwrap());
        let error = f
            .provision(&frozen_tools_only(), &empty)
            .unwrap_err()
            .to_string();
        assert!(error.contains("turbo.lock declarations changed"), "{error}");
        assert!(
            error.contains(if removed { ".nvmrc" } else { ".node-version" }),
            "{error}"
        );
        assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
        assert_eq!(empty.hits(), 0);
    }
}

#[test]
fn uv_lock_missing_and_declaration_drift_fail_before_any_effect() {
    let f = Fixture::new();
    fs::remove_file(f.owned.root().join(".nvmrc")).unwrap();
    fs::remove_file(f.owned.root().join("package.json")).unwrap();
    fs::write(
        f.owned.root().join("turbo.json"),
        r#"{"futureFlags":{"experimentalSetup":true,"experimentalPythonWorkspaces":true}}"#,
    )
    .unwrap();
    fs::write(
        f.owned.root().join("pyproject.toml"),
        "[tool.uv]\nrequired-version = \">=0.13\"\n[tool.uv.workspace]\nmembers = []\n",
    )
    .unwrap();
    let artifact = json!({
        "url":"https://releases.astral.sh/github/uv/releases/download/0.13.0/uv-x86_64-unknown-linux-gnu.tar.gz",
        "sha256":"1".repeat(64),
        "format":"tar-gz",
        "rootPrefix":"uv-x86_64-unknown-linux-gnu",
        "executables":{"uv":"uv","uvx":"uvx"}
    });
    let lock = json!({"schemaVersion":0,"tools":{
        "uv":{"adapter":"uv","version":"0.13.0",
            "declarations":[{"file":"pyproject.toml","field":"tool.uv.required-version","request":"==0.13.*"}],
            "installation":{"kind":"managed","artifacts":{f.selector:{"distribution":artifact}}}}
    }});
    fs::write(f.owned.root().join("turbo.lock"), lock.to_string()).unwrap();
    let ecosystems = Ecosystems {
        python: true,
        ..Default::default()
    };
    let empty = LoopbackServer::new([], |_| {}).unwrap();
    let lock_before = fs::read(f.owned.root().join("turbo.lock")).unwrap();
    let project_before = fs::read(f.owned.root().join("pyproject.toml")).unwrap();
    let before = snapshot(f.owned.root().parent().unwrap());
    let error = f
        .run(&frozen_tools_only(), f.sources_with(ecosystems), &empty)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(
            "turbo.lock declarations changed: uv: pyproject.toml (tool.uv.required-version)"
        ),
        "{error}"
    );
    assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
    assert_eq!(
        fs::read(f.owned.root().join("turbo.lock")).unwrap(),
        lock_before
    );
    assert_eq!(
        fs::read(f.owned.root().join("pyproject.toml")).unwrap(),
        project_before
    );
    assert!(!f.owned.root().join(".turbo").exists());
    assert!(!f.owned.root().join("uv.lock").exists());

    fs::remove_file(f.owned.root().join("turbo.lock")).unwrap();
    let before = snapshot(f.owned.root().parent().unwrap());
    let error = f
        .run(&frozen_tools_only(), f.sources_with(ecosystems), &empty)
        .unwrap_err()
        .to_string();
    assert!(error.contains("frozen mode requires turbo.lock"), "{error}");
    assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
    assert_eq!(empty.hits(), 0);

    fs::write(f.owned.root().join("turbo.lock"), lock.to_string()).unwrap();
    let artifacts: serde_json::Map<_, _> = [
        ("macos-x64", "x86_64-apple-darwin"),
        ("macos-arm64", "aarch64-apple-darwin"),
        ("linux-x64-gnu", "x86_64-unknown-linux-gnu"),
        ("linux-arm64-gnu", "aarch64-unknown-linux-gnu"),
    ]
    .into_iter()
    .map(|(platform, target)| {
        let url = format!(
            "https://releases.astral.sh/github/uv/releases/download/0.13.0/uv-{target}.tar.gz"
        );
        let artifact = json!({"url":url,"sha256":"1".repeat(64),"format":"tar-gz",
            "rootPrefix":format!("uv-{target}"),"executables":{"uv":"uv","uvx":"uvx"}});
        (platform.to_owned(), json!({"distribution": artifact}))
    })
    .collect();
    let mut updated: Value =
        serde_json::from_slice(&fs::read(f.owned.root().join("turbo.lock")).unwrap()).unwrap();
    updated["tools"]["uv"]["declarations"][0]["request"] = json!(">=0.13");
    updated["tools"]["uv"]["installation"]["artifacts"] = artifacts.into();
    fs::write(f.owned.root().join("turbo.lock"), updated.to_string()).unwrap();
    let before = snapshot(f.owned.root().parent().unwrap());
    let error = check::run(
        &f.discovery(),
        f.sources_with(ecosystems),
        &HostToolConfig::default(),
        &Dependencies::tools_only(),
        Some(f.owned.home()),
        || f.policy(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("is not installed in the tool store; run turbo setup"),
        "{error}"
    );
    assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
    assert!(!f.owned.root().join(".turbo").exists());
}

#[test]
fn invalid_locked_selections_fail_before_any_effect() {
    let empty = LoopbackServer::new([], |_| {}).unwrap();
    for case in 0..5 {
        let mut f = Fixture::new();
        match case {
            0 => {
                f.lock["tools"]["node"]["adapter"] = json!("generic-download");
                f.save_lock();
            }
            1 => {
                f.lock["tools"]["node"]["installation"]["artifacts"]
                    .as_object_mut()
                    .unwrap()
                    .values_mut()
                    .next()
                    .unwrap()["distribution"]["url"] = json!("https://evil.test/node.tar.gz");
                f.save_lock();
            }
            2 => {
                f.lock["tools"]["node"]["installation"]["artifacts"] = json!({"windows-x64": f.lock["tools"]["node"]["installation"]["artifacts"]
                        .as_object()
                        .unwrap()
                        .values()
                        .next()
                        .unwrap()
                        .clone()});
                f.save_lock();
            }
            3 => {
                fs::write(f.owned.root().join(".nvmrc"), "26.0.0\n").unwrap();
                f.lock["tools"]["node"]["declarations"][0]["request"] = json!("26.0.0");
                f.save_lock();
            }
            _ => {
                f.lock["tools"]["pnpm"]["version"] = json!("11.0.0");
                f.save_lock();
            }
        }
        let before = snapshot(f.owned.root().parent().unwrap());
        let error = f.provision(&frozen_tools_only(), &empty).unwrap_err();
        let text = error.to_string();
        match case {
            0 => {
                assert!(text.contains("turbo.lock"), "{text}");
            }
            1 => assert!(
                text.contains("invalid locked Node artifact or mappings"),
                "{text}"
            ),
            2 => assert!(text.contains("locked Node"), "{text}"),
            3 => assert!(
                text.contains("locked Node does not satisfy native declarations"),
                "{text}"
            ),
            _ => assert!(text.contains("pnpm") || text.contains("lock"), "{text}"),
        }
        let local = f.provision(
            &request(
                RequestFlags {
                    no_frozen: true,
                    tools_only: true,
                    ..Default::default()
                },
                false,
            ),
            &empty,
        );
        let local = match local {
            Ok(_) => panic!("case {case} local unexpectedly succeeded"),
            Err(error) => error,
        };
        if case == 1 {
            assert!(
                error_chain(&local).contains("invalid locked Node artifact or mappings"),
                "case 1 local: {}",
                error_chain(&local)
            );
        }
        assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
        assert_eq!(empty.hits(), 0);
        assert!(!f.owned.root().join(".turbo").exists());
        f.no_execution();
    }
}

#[test]
fn missing_committed_javascript_locks_fail_before_writers_in_every_mode() {
    let f = Fixture::new();
    fs::write(
        f.owned.root().join("package.json"),
        r#"{"packageManager":"npm@11.6.1"}"#,
    )
    .unwrap();
    let discovery = f.discovery();
    let sources = f.sources();
    let before = snapshot(f.owned.root().parent().unwrap());
    for (flags, ci) in [
        (
            RequestFlags {
                tools_only: false,
                ..Default::default()
            },
            false,
        ),
        (
            RequestFlags {
                plan: true,
                ..Default::default()
            },
            false,
        ),
        (
            RequestFlags {
                check: true,
                ..Default::default()
            },
            false,
        ),
        (
            RequestFlags {
                frozen: true,
                ..Default::default()
            },
            true,
        ),
    ] {
        let request = SetupRequest::new(flags, ci).unwrap();
        let plan = effective::Plan::new(
            discovery.policy(),
            [ToolchainId::JAVASCRIPT],
            request.tools_only,
        );
        let Err(error) = Dependencies::select(&discovery, &plan, &sources, &request) else {
            panic!("{flags:?} unexpectedly selected dependencies");
        };
        let error = error.to_string();
        assert!(
            error.contains(
                "npm dependency setup requires a committed npm-shrinkwrap.json or \
                 package-lock.json"
            ),
            "{flags:?}: {error}"
        );
        assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
        assert!(!f.owned.root().join(".turbo").exists());
    }
    assert!(!f.owned.root().join("package-lock.json").exists());
    assert!(!f.owned.root().join("npm-shrinkwrap.json").exists());
}

#[test]
fn check_reports_missing_damaged_and_drifted_installations_readonly() {
    let empty = LoopbackServer::new([], |_| {}).unwrap();
    let f = Fixture::new();
    let before = snapshot(f.owned.root().parent().unwrap());
    assert!(matches!(
        f.check(),
        Err(Error::Install(turborepo_tool_install::Error::NotInstalled(
            _
        )))
    ));
    assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
    assert_eq!(empty.hits(), 0);
    f.no_execution();

    let healthy = Fixture::new();
    let healthy_upstream = install(&healthy);
    let before = snapshot(healthy.owned.root().parent().unwrap());
    assert_eq!(healthy.check().unwrap(), 0);
    assert_eq!(snapshot(healthy.owned.root().parent().unwrap()), before);
    assert_eq!(healthy_upstream.hits(), 3);
    healthy.no_execution();

    for case in 0..11 {
        let mut f = Fixture::new();
        let upstream = install(&f);
        let hits = upstream.hits();
        let current_bin = f.activation().bin().to_path_buf();
        match case {
            0 => fs::remove_dir_all(current_bin.parent().unwrap()).unwrap(),
            1 => damage(&f.tree("node").join("resource"), "damage"),
            2 => fs::remove_file(f.tree("pnpm").join("dist/resource")).unwrap(),
            3 => fs::write(f.owned.root().join(".nvmrc"), "26.0.0\n").unwrap(),
            4 => {
                f.lock["tools"]["pnpm"]["version"] = json!("11.0.0");
                f.save_lock();
            }
            5 => fs::remove_file(f.owned.root().join("turbo.lock")).unwrap(),
            6 => fs::write(f.owned.root().join("turbo.lock"), "invalid").unwrap(),
            7 => {
                f.lock["tools"]["node"]["installation"]["artifacts"]
                    .as_object_mut()
                    .unwrap()
                    .values_mut()
                    .next()
                    .unwrap()["distribution"]["sha256"] = json!("0".repeat(64));
                f.save_lock();
            }
            8 => fs::write(
                f.owned.root().join("package.json"),
                r#"{"packageManager":"pnpm@11.0.0"}"#,
            )
            .unwrap(),
            9 => {
                let node = current_bin.join("node");
                fs::remove_file(&node).unwrap();
                std::os::unix::fs::symlink(f.tree("pnpm").join("bin/pnpm.cjs"), &node).unwrap();
            }
            _ => {
                fs::write(f.owned.root().join(".nvmrc"), "26.0.0\n").unwrap();
                f.lock["tools"]["node"]["declarations"][0]["request"] = json!("26.0.0");
                f.save_lock();
            }
        }
        let after_mutation = snapshot(f.owned.root().parent().unwrap());
        if case == 6 {
            let error = Snapshot::capture_with(f.owned.root(), Ecosystems::default())
                .unwrap_err()
                .to_string();
            assert!(error.contains("invalid turbo.lock"), "{error}");
        } else {
            let error = match f.check() {
                Ok(_) => panic!("case {case} unexpectedly ready"),
                Err(error) => error.to_string(),
            };
            assert!(
                error.contains("turbo setup") || error.contains("lock"),
                "case {case}: {error}"
            );
            match case {
                1 | 2 => assert!(
                    error.contains(
                        "changed since turbo setup installed it; run turbo setup --force"
                    ),
                    "case {case}: {error}"
                ),
                3 | 10 => assert!(
                    error.contains("declarations") || error.contains("native"),
                    "case {case}: {error}"
                ),
                _ => {}
            }
        }
        assert_eq!(snapshot(f.owned.root().parent().unwrap()), after_mutation);
        assert_eq!(upstream.hits(), hits);
        f.no_execution();
    }
}

#[test]
fn check_rejects_unsupported_policy_and_adapters_without_mutation_or_traffic() {
    let empty = LoopbackServer::new([], |_| {}).unwrap();
    for case in 0..3 {
        let mut f = Fixture::new();
        let upstream = install(&f);
        let hits = upstream.hits();
        match case {
            0 => fs::write(
                f.owned.root().join("turbo.json"),
                r#"{"futureFlags":{"experimentalSetup":true},"setup":{}}"#,
            )
            .unwrap(),
            1 => {
                f.lock["tools"]["node"]["adapter"] = json!("generic-download");
                f.save_lock();
            }
            _ => {
                fs::write(
                    f.owned.root().join("package.json"),
                    r#"{"packageManager":"npm@11.0.0"}"#,
                )
                .unwrap();
            }
        }
        let before = snapshot(f.owned.root().parent().unwrap());
        assert!(f.check().is_err(), "case {case}");
        assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
        assert_eq!(upstream.hits(), hits);
        assert_eq!(empty.hits(), 0);
        f.no_execution();
    }
}

#[test]
fn damaged_installations_are_reported_by_plan_and_repaired_by_provision() {
    let empty = LoopbackServer::new([], |_| {}).unwrap();
    for case in 0..5 {
        let mut f = Fixture::new();
        install(&f);
        let current_bin = f.activation().bin().to_path_buf();
        match case {
            0 => damage(&f.tree("node").join("resource"), "damage"),
            1 => fs::remove_file(f.tree("pnpm").join("dist/resource")).unwrap(),
            2 => fs::remove_dir_all(current_bin.parent().unwrap()).unwrap(),
            3 => {
                damage(&f.tree("node").join("resource"), "damage");
                let node = current_bin.join("node");
                fs::remove_file(&node).unwrap();
                std::os::unix::fs::symlink(f.tree("pnpm").join("bin/pnpm.cjs"), &node).unwrap();
            }
            _ => {
                f.lock["tools"]["node"]["installation"]["artifacts"]
                    .as_object_mut()
                    .unwrap()
                    .values_mut()
                    .next()
                    .unwrap()["distribution"]["sha256"] = json!("0".repeat(64));
                f.save_lock();
            }
        }
        let before = snapshot(f.owned.root().parent().unwrap());
        for force in [false, true] {
            let report = f.plan_report(force).unwrap();
            let action = match case {
                _ if force => "re-verify (--force)",
                2 | 3 => "repair (damaged installation)",
                4 => "repair (installation does not match turbo.lock)",
                _ => "reuse",
            };
            assert!(
                report.contains(&format!("  node 24.0.0: {action}")),
                "case {case} force={force}: {report}"
            );
        }
        assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
        assert_eq!(empty.hits(), 0);
        if matches!(case, 0 | 1) {
            let upstream = f.upstream(false, None);
            f.provision(&force_tools_only(), &upstream).unwrap();
            assert_eq!(f.check().unwrap(), 0);
        }
        f.no_execution();
    }
}

#[test]
fn missing_exported_file_is_reported_by_plan_and_repaired_by_plain_provision() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    install(&f);
    let cjs = f.tree("pnpm").join("bin/pnpm.cjs");
    fs::set_permissions(cjs.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(&cjs).unwrap();
    let report = f.plan_report(false).unwrap();
    assert!(
        report.contains("  node 24.0.0: reuse\n    Installed: "),
        "{report}"
    );
    assert!(
        report.contains("  pnpm 10.0.0: repair (damaged installation)\n    Declaration:"),
        "{report}"
    );
    let upstream = f.upstream(false, None);
    f.provision(&frozen_tools_only(), &upstream).unwrap();
    assert!(cjs.is_file());
    assert_eq!(f.check().unwrap(), 0);
    f.no_execution();
}

#[test]
fn unsealed_installations_are_reported_and_repaired_without_traffic() {
    let f = Fixture::new();
    install(&f);
    let seal = f.activation().bin().with_file_name("seal.json");
    fs::remove_file(&seal).unwrap();
    let before = snapshot(f.owned.root().parent().unwrap());
    let report = f.plan_report(false).unwrap();
    assert!(report.contains("repair (damaged installation)"), "{report}");
    assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
    let upstream = f.upstream(false, None);
    let result = f.provision(&frozen_tools_only(), &upstream);
    if result.is_err() {
        let report = f.plan_report(true).unwrap();
        assert!(report.contains("re-verify (--force)"), "{report}");
        let upstream = f.upstream(false, None);
        f.provision(&force_tools_only(), &upstream).unwrap();
    }
    assert_eq!(f.check().unwrap(), 0);
    f.no_execution();
}

#[test]
fn provisioning_failures_preserve_prior_installation_and_never_publish_partial() {
    for case in 0..9 {
        let mut f = Fixture::new();
        let first = install(&f);
        let selected = f.manifest().unwrap();
        let old_node = f.tree("node");
        let old_pnpm = f.tree("pnpm");
        let prefix = f
            .node_path
            .rsplit('/')
            .next()
            .unwrap()
            .trim_end_matches(".tar.gz");
        f.node = archive(
            prefix,
            &[
                ("bin/node", b"#!/bin/sh\ntouch probe-ran\nexit 91\n"),
                ("resource", b"new resource"),
            ],
        );
        let artifacts = f.lock["tools"]["node"]["installation"]["artifacts"]
            .as_object_mut()
            .unwrap();
        artifacts.values_mut().next().unwrap()["distribution"]["sha256"] = json!(sha256(&f.node));
        f.pnpm = archive(
            "package",
            &[
                (
                    "package.json",
                    br#"{"name":"pnpm","version":"10.0.0","bin":{"pnpm":"bin/pnpm.cjs","pnpx":"bin/pnpx.cjs"}}"#,
                ),
                ("bin/pnpm.cjs", b"throw new Error('must not run');"),
                ("bin/pnpx.cjs", b"throw new Error('must not run');"),
                ("dist/resource", b"new pnpm resource"),
            ],
        );
        f.lock["tools"]["pnpm"]["installation"]["artifacts"]["any"]["package"]["sha256"] =
            json!(sha256(&f.pnpm));
        f.save_lock();
        let drift = match case {
            1 => Some((f.owned.root().join(".nvmrc"), "26.0.0".into())),
            2 => Some((f.owned.root().join("turbo.lock"), format!("{} ", f.lock))),
            3 => Some((f.owned.root().join("apps/web/turbo.json"), ENABLED.into())),
            4 => Some((
                f.owned.root().join("apps/web/pnpm-workspace.yaml"),
                "packages: []".into(),
            )),
            5 => Some((
                f.owned.root().join("apps/web/.git"),
                "gitdir: /not-probed\n".into(),
            )),
            6 => Some((f.owned.root().join("turbo.json"), UNSUPPORTED_SETUP.into())),
            7 => Some((f.owned.root().join("package.json"), "{}".into())),
            8 => Some((
                f.owned.root().join("apps/web/package.json"),
                r#"{"workspaces":[]}"#.into(),
            )),
            _ => None,
        };
        let upstream = f.upstream(case == 0, drift);
        assert!(
            f.provision(&frozen_tools_only(), &upstream).is_err(),
            "case {case}"
        );
        assert_eq!(upstream.hits(), 3, "case {case}");
        assert_eq!(f.manifest().unwrap(), selected, "case {case}");
        assert!(old_node.join("bin/node").is_file(), "case {case}");
        assert!(old_pnpm.join("package.json").is_file(), "case {case}");
        f.no_execution();
        drop(first);
    }
    let f = Fixture::new();
    let upstream = f.upstream(true, None);
    assert!(f.provision(&frozen_tools_only(), &upstream).is_err());
    assert_eq!(upstream.hits(), 3);
    assert!(f.manifest().is_none());
    assert_eq!(f.trees(), 0);
    f.no_execution();
}

#[test]
fn force_reverifies_healthy_trees_and_restages_only_damage() {
    for flags in [
        RequestFlags {
            force: true,
            no_frozen: true,
            tools_only: true,
            ..Default::default()
        },
        RequestFlags {
            force: true,
            frozen: true,
            tools_only: true,
            ..Default::default()
        },
    ] {
        let f = Fixture::new();
        let upstream = install(&f);
        let before = f.manifest().unwrap();
        let current = f.activation();
        let lock = fs::read(f.owned.root().join("turbo.lock")).unwrap();
        let declaration = fs::read(f.owned.root().join("package.json")).unwrap();
        assert_eq!(upstream.hits(), 3);
        f.provision(&request(flags, false), &upstream).unwrap();
        assert_eq!(upstream.hits(), 3);
        assert_eq!(f.manifest().unwrap(), before);

        let node = f.tree("node").join("resource");
        damage(&node, "damage");
        f.provision(&request(flags, false), &upstream).unwrap();
        assert_eq!(upstream.hits(), 4);
        assert_eq!(upstream.requests()[3], f.node_path);
        let repaired = f.activation();
        assert_eq!(repaired.bin(), current.bin());
        assert_eq!(fs::read(&node).unwrap(), b"node resource");
        f.provision(&request(flags, false), &upstream).unwrap();
        assert_eq!(upstream.hits(), 4);
        assert_eq!(f.manifest().unwrap(), before);
        assert_eq!(fs::read(f.owned.root().join("turbo.lock")).unwrap(), lock);
        assert_eq!(
            fs::read(f.owned.root().join("package.json")).unwrap(),
            declaration
        );
        assert_eq!(f.check().unwrap(), 0);
        f.no_execution();
    }
}

#[test]
fn force_validation_rejects_missing_stale_and_unsupported_locks_before_mutation() {
    let empty = LoopbackServer::new([], |_| {}).unwrap();
    for case in 0..7 {
        let mut f = Fixture::new();
        match case {
            0 => fs::remove_file(f.owned.root().join("turbo.lock")).unwrap(),
            1 => fs::write(f.owned.root().join(".nvmrc"), "26.x").unwrap(),
            2 => {
                let artifacts = f.lock["tools"]["node"]["installation"]["artifacts"]
                    .as_object_mut()
                    .unwrap();
                let artifact = artifacts.values().next().unwrap().clone();
                artifacts.clear();
                artifacts.insert("windows-x64".into(), artifact);
                f.save_lock();
            }
            3 => {
                f.lock["tools"]["node"]["adapter"] = json!("generic-download");
                f.save_lock();
            }
            4 => fs::write(
                f.owned.root().join("package.json"),
                r#"{"packageManager":"npm@11.0.0"}"#,
            )
            .unwrap(),
            5 => fs::write(f.owned.root().join(".node-version"), "26.0.0").unwrap(),
            _ => {
                let pin = format!("pnpm@10.0.0+sha256.{}", "0".repeat(64));
                f.declare(json!({"packageManager": pin}));
            }
        }
        let before = snapshot(f.owned.root().parent().unwrap());
        let lock = fs::read(f.owned.root().join("turbo.lock")).ok();
        assert!(
            f.provision(&force_tools_only(), &empty).is_err(),
            "case {case}"
        );
        assert_eq!(empty.hits(), 0);
        assert!(!f.owned.root().join(".turbo").exists());
        assert_eq!(f.manifest(), None);
        assert_eq!(fs::read(f.owned.root().join("turbo.lock")).ok(), lock);
        assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
        f.no_execution();
    }
}

#[test]
fn force_late_failures_keep_the_previous_record() {
    for case in 0..6 {
        let f = Fixture::new();
        install(&f);
        let before = f.manifest().unwrap();
        let old_bin = f.activation().bin().to_path_buf();
        let old_node = f.tree("node");
        let old_pnpm = f.tree("pnpm");
        damage(&old_node.join("resource"), "damaged");
        damage(&old_pnpm.join("dist/resource"), "damaged");
        let lock = fs::read(f.owned.root().join("turbo.lock")).unwrap();
        let drift = match case {
            2 => Some((f.owned.root().join(".nvmrc"), "26.0.0".into())),
            3 => Some((f.owned.root().join("turbo.lock"), format!("{} ", f.lock))),
            4 => Some((f.owned.root().join("apps/web/turbo.json"), ENABLED.into())),
            5 => Some((f.owned.root().join("turbo.json"), UNSUPPORTED_SETUP.into())),
            _ => None,
        };
        let mut corrupted = f;
        if case == 0 {
            corrupted.node = b"corrupt Node".to_vec();
        }
        let upstream = corrupted.upstream(case == 1, drift);
        assert!(
            corrupted.provision(&force_tools_only(), &upstream).is_err(),
            "case {case}"
        );
        let hits = upstream.hits();
        assert!(
            if case == 0 {
                (1..=3).contains(&hits)
            } else {
                hits == 3
            },
            "case {case}: {hits}"
        );
        assert_eq!(corrupted.manifest().unwrap(), before, "case {case}");
        assert_eq!(
            corrupted.activation().bin(),
            old_bin.as_path(),
            "case {case}"
        );
        assert_eq_bytes(&old_node.join("resource"), b"damaged");
        assert_eq!(
            fs::read(old_pnpm.join("dist/resource")).unwrap(),
            b"damaged",
            "case {case}"
        );
        if case != 3 {
            assert_eq!(
                fs::read(corrupted.owned.root().join("turbo.lock")).unwrap(),
                lock,
                "case {case}"
            );
        }
        corrupted.no_execution();
    }
}

#[test]
fn offline_names_missing_and_damaged_trees_and_recovers_without_traffic() {
    let empty = LoopbackServer::new([], |_| {}).unwrap();
    let fresh = Fixture::new();
    let error = fresh
        .provision(&offline_tools_only(), &empty)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(
            "offline setup needs tools that are missing or changed in the tool store; nothing was \
             installed"
        ),
        "{error}"
    );
    assert!(error.contains(&missing_node(&fresh)), "{error}");
    assert!(error.contains(&missing_pnpm(&fresh)), "{error}");
    assert!(fresh.manifest().is_none());
    assert_eq!(fresh.trees(), 0);
    assert!(!fresh.owned.root().join(".turbo/bin").exists());
    fresh.no_execution();

    for case in 0..5 {
        let f = Fixture::new();
        install(&f);
        let bin = f.activation().bin().to_path_buf();
        let before = snapshot(f.owned.root().parent().unwrap());
        assert_eq!(
            f.provision(&offline_tools_only(), &empty)
                .unwrap()
                .rows
                .len(),
            2
        );
        assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
        assert_eq!(empty.hits(), 0);

        match case {
            0 => fs::remove_dir_all(bin.parent().unwrap()).unwrap(),
            1 => fs::remove_file(f.tree("node").join("bin/node")).unwrap(),
            2 => fs::remove_file(f.tree("pnpm").join("dist/resource")).unwrap(),
            3 => damage(&f.tree("node").join("resource"), "damaged"),
            _ => fs::remove_file(bin.join("pnpx")).unwrap(),
        }
        let after_mutation = snapshot(f.owned.root().parent().unwrap());
        match case {
            0 | 4 => {
                let report = f.provision(&offline_tools_only(), &empty).unwrap();
                assert_eq!(report.rows.len(), 2);
                assert_eq!(f.check().unwrap(), 0);
            }
            1 | 3 => {
                let error = f
                    .provision(&offline_tools_only(), &empty)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains(&missing_node(&f)), "case {case}: {error}");
                assert!(
                    !error.contains("pnpm 10.0.0 [package]"),
                    "case {case}: {error}"
                );
                assert_eq!(snapshot(f.owned.root().parent().unwrap()), after_mutation);
            }
            _ => {
                let error = f
                    .provision(&offline_tools_only(), &empty)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains(&missing_pnpm(&f)), "case {case}: {error}");
                assert!(
                    !error.contains("node 24.0.0 [distribution]"),
                    "case {case}: {error}"
                );
                assert_eq!(snapshot(f.owned.root().parent().unwrap()), after_mutation);
            }
        }
        assert_eq!(empty.hits(), 0);
        f.no_execution();
    }
}

#[test]
fn offline_rejects_missing_and_stale_locks_and_keeps_healthy_repeat_readonly() {
    let empty = LoopbackServer::new([], |_| {}).unwrap();
    for case in 0..3 {
        let f = Fixture::new();
        let upstream = install(&f);
        let hits = upstream.hits();
        match case {
            0 => fs::remove_file(f.owned.root().join("turbo.lock")).unwrap(),
            1 => fs::write(f.owned.root().join(".nvmrc"), "26.0.0").unwrap(),
            _ => fs::write(
                f.owned.root().join("package.json"),
                r#"{"packageManager":"pnpm@11.0.0"}"#,
            )
            .unwrap(),
        }
        let before = snapshot(f.owned.root().parent().unwrap());
        let error = f
            .provision(&offline_tools_only(), &empty)
            .unwrap_err()
            .to_string();
        let expected = match case {
            0 => "offline setup requires turbo.lock",
            1 => "offline setup cannot resolve changed tool declarations",
            _ => "offline setup cannot resolve changed tool declarations",
        };
        assert!(error.contains(expected), "case {case}: {error}");
        assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
        assert_eq!(upstream.hits(), hits);
        assert!(f.check().is_err(), "case {case}");
        assert!(f.plan_report(false).is_err(), "case {case}");
        assert_eq!(empty.hits(), 0);
        f.no_execution();
    }
    let f = Fixture::new();
    let upstream = install(&f);
    let hits = upstream.hits();
    let before = snapshot(f.owned.root().parent().unwrap());
    assert_eq!(
        f.provision(&offline_tools_only(), &empty)
            .unwrap()
            .rows
            .len(),
        2
    );
    assert_eq!(
        f.provision(&offline_force_tools_only(), &empty)
            .unwrap()
            .rows
            .len(),
        2
    );
    assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
    assert_eq!(upstream.hits(), hits);
    assert_eq!(empty.hits(), 0);
    assert_eq!(f.check().unwrap(), 0);
    assert!(f.plan_report(false).unwrap().contains("reuse"));
    f.no_execution();
}

#[test]
fn offline_validation_rejects_update_lock_force_and_no_lock_combinations() {
    let f = Fixture::new();
    let upstream = install(&f);
    let hits = upstream.hits();
    let before = snapshot(f.owned.root().parent().unwrap());
    for (flags, expected) in [
        (
            RequestFlags {
                offline: true,
                no_frozen: true,
                tools_only: true,
                update_lock: true,
                ..Default::default()
            },
            "offline cannot resolve --update-lock",
        ),
        (
            RequestFlags {
                offline: true,
                force: true,
                no_frozen: true,
                tools_only: true,
                update_lock: true,
                ..Default::default()
            },
            "this setup mode is not implemented",
        ),
        (
            RequestFlags {
                offline: true,
                no_lock: true,
                tools_only: true,
                ..Default::default()
            },
            "this setup mode is not implemented",
        ),
    ] {
        let request = request(flags, false);
        let error = validate(&request, request.tools_only)
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
    }
    assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
    assert_eq!(upstream.hits(), hits);
    f.no_execution();
}
