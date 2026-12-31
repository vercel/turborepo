#![allow(clippy::unwrap_used)]

use std::{
    cell::{Cell, RefCell},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use serde_json::json;
use turbopath::AbsoluteSystemPathBuf;
use turborepo_setup::{
    SetupSession,
    git::FakeGit,
    lock::{Ecosystems, Platform, Snapshot},
    source_policy::ToolDownloadPolicy,
    test_support::{LoopbackServer, OwnedSetupFixture},
};
use turborepo_tool_install::{Reuse, Selection};

use super::*;
use crate::setup::{CatalogResolver, RequestFlags, trust, validate};

const ENABLED: &str = r#"{"futureFlags":{"experimentalSetup":true}}"#;
const UNSUPPORTED_SETUP: &str =
    r#"{"futureFlags":{"experimentalSetup":true},"setup":{"unknown":true}}"#;
const NODE_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PNPM_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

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

fn io_error(
    operation: &'static str,
) -> impl FnOnce(std::io::Error) -> turborepo_tool_install::Error {
    move |source| turborepo_tool_install::Error::Io { operation, source }
}

struct Fixture {
    owned: OwnedSetupFixture,
    git: Arc<FakeGit>,
    lock: serde_json::Value,
    node_path: String,
}

impl Fixture {
    fn new() -> Self {
        let owned = OwnedSetupFixture::new().unwrap();
        let root = owned.root();
        owned.fake_git().unwrap();
        fs::write(root.join("turbo.json"), ENABLED).unwrap();
        fs::write(root.join(".nvmrc"), "24.0.0\n").unwrap();
        fs::write(
            root.join("package.json"),
            r#"{"packageManager":"pnpm@10.0.0","scripts":{"build":"touch task-ran"}}"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("apps/web/src")).unwrap();
        let (platform, spelling) = match provision::platform().unwrap() {
            Platform::MacosArm64 => ("macos-arm64", "darwin-arm64"),
            Platform::MacosX64 => ("macos-x64", "darwin-x64"),
            Platform::LinuxX64Gnu => ("linux-x64-gnu", "linux-x64"),
            Platform::LinuxArm64Gnu => ("linux-arm64-gnu", "linux-arm64"),
            _ => unreachable!("plan tests run on POSIX hosts"),
        };
        let prefix = format!("node-v24.0.0-{spelling}");
        let node_path = format!("/dist/v24.0.0/{prefix}.tar.gz");
        let lock = json!({"schemaVersion":0,"tools":{
            "node":{"adapter":"node","version":"24.0.0","declarations":[{"file":".nvmrc","request":"24.0.0"}],
                "installation":{"kind":"managed","artifacts":{platform:{"distribution":{
                    "url":format!("https://nodejs.org{node_path}"),"sha256":NODE_SHA,
                    "format":"tar-gz","rootPrefix":prefix,"executables":{"node":"bin/node"}
                }}}}},
            "pnpm":{"adapter":"pnpm","version":"10.0.0","declarations":[{"file":"package.json","field":"/packageManager","request":"pnpm@10.0.0"}],
                "installation":{"kind":"managed","artifacts":{"any":{"package":{
                    "url":"https://registry.npmjs.org/pnpm/-/pnpm-10.0.0.tgz","sha256":PNPM_SHA,
                    "format":"tar-gz","rootPrefix":"package","executables":{"pnpm":"bin/pnpm.cjs","pnpx":"bin/pnpx.cjs"}
                }}}}}
        }});
        fs::write(root.join("turbo.lock"), lock.to_string()).unwrap();
        Self {
            owned,
            git: FakeGit::shared(),
            lock,
            node_path,
        }
    }

    fn discovery(&self) -> Discovery {
        let invocation = AbsoluteSystemPathBuf::try_from(self.owned.root()).unwrap();
        Discovery::capture_at(Some("apps/web/src"), None, &invocation, self.git.clone()).unwrap()
    }

    fn sources(&self) -> Snapshot {
        Snapshot::capture_with(self.owned.root(), Ecosystems::default()).unwrap()
    }

    fn policy(&self) -> Result<ToolDownloadPolicy, Error> {
        Ok(self
            .owned
            .policy_at(&self.owned.root().join("apps/web/src"))?)
    }

    fn transports(&self, origin: &str) -> provision::Transports {
        use turborepo_setup::{
            bun_provision::BunTransport, go_resolution::GoTransport, node_provision::NodeTransport,
            pnpm_provision::PnpmTransport, python_resolution::PythonTransport,
            registry_resolution::RegistryTransport, rustup_provision::RustupTransport,
            uv_resolution::UvTransport,
        };

        provision::Transports {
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

    fn plan_report(
        &self,
        request: &SetupRequest,
        upstream: &LoopbackServer,
    ) -> Result<String, Error> {
        let dependencies = Dependencies::tools_only();
        super::report(
            &self.discovery(),
            self.sources(),
            request,
            &dependencies,
            Some(self.transports(upstream.origin())),
            &NoCatalog,
            || self.policy(),
            &|_| {},
            &SetupSession::new(),
        )
    }

    fn install(&self) {
        let sources = self.sources();
        let lock = sources.previous_lock().unwrap();
        let tools = provision::plans(&sources, lock).unwrap().tools();
        let store = trust::user_store(Some(self.owned.home()), self.owned.root()).unwrap();
        let trust = trust::TrustStore::new(&store, self.owned.root()).unwrap();
        let selection = Selection::new(tools).unwrap();
        let session = store.begin_setup(self.owned.root(), Reuse::Sealed).unwrap();
        session
            .ensure(
                &selection,
                |tool, tree| {
                    for relative in tool.tree_files() {
                        let path = tree.join(relative);
                        fs::create_dir_all(path.parent().unwrap())
                            .map_err(io_error("stage directory"))?;
                        fs::write(&path, "#!/bin/sh\ntouch probe-ran\nexit 91\n")
                            .map_err(io_error("stage file"))?;
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
                            .map_err(io_error("stage mode"))?;
                    }
                    fs::write(tree.join("resource"), "fixture resource")
                        .map_err(io_error("stage resource"))?;
                    Ok(())
                },
                |env| trust.publish(env, None).map_err(io_error("publish record")),
            )
            .unwrap();
    }

    fn installed_trees(&self) -> (PathBuf, PathBuf) {
        let sources = self.sources();
        let lock = sources.previous_lock().unwrap();
        let tools = provision::plans(&sources, lock).unwrap().tools();
        let store = trust::user_store(Some(self.owned.home()), self.owned.root()).unwrap();
        let tree = |id: &str| {
            let tool = tools.iter().find(|tool| tool.id == id).unwrap();
            store.sealed_tree(tool).unwrap().unwrap()
        };
        (tree("node"), tree("pnpm"))
    }

    fn expected_plan(&self, node: &Path, pnpm: &Path) -> String {
        format!(
            "Using versions in turbo.lock:\n\nToolchains\n\
             \x20 node 24.0.0: reuse\n    Installed: {}\n    Declaration: .nvmrc (24.0.0)\n    Source: https://nodejs.org{}\n    SHA-256: {NODE_SHA}\n\n\
             \x20 pnpm 10.0.0: reuse\n    Installed: {}\n    Declaration: package.json#/packageManager (pnpm@10.0.0)\n    Source: https://registry.npmjs.org/pnpm/-/pnpm-10.0.0.tgz\n    SHA-256: {PNPM_SHA}",
            node.join("bin/node").display(),
            self.node_path,
            pnpm.display(),
        )
    }

    fn save_lock(&self) {
        fs::write(self.owned.root().join("turbo.lock"), self.lock.to_string()).unwrap();
    }

    fn activation_bin(&self) -> PathBuf {
        let store = trust::user_store(Some(self.owned.home()), self.owned.root()).unwrap();
        trust::TrustStore::new(&store, self.owned.root())
            .unwrap()
            .recorded()
            .unwrap()
            .unwrap()
            .activation
            .bin()
            .to_path_buf()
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

fn plan_flags() -> RequestFlags {
    RequestFlags {
        plan: true,
        tools_only: true,
        ..Default::default()
    }
}

fn assert_action(report: &str, action: &str) {
    for expected in [
        format!("  node 24.0.0: {action}"),
        format!("  pnpm 10.0.0: {action}"),
    ] {
        assert!(
            report.lines().any(|line| line == expected),
            "{expected}: {report}"
        );
    }
}

fn assert_installed_paths(report: &str, node: &Path, pnpm: &Path) {
    for expected in [
        format!("    Installed: {}", node.join("bin/node").display()),
        format!("    Installed: {}", pnpm.display()),
    ] {
        assert!(
            report.lines().any(|line| line == expected),
            "{expected}: {report}"
        );
    }
}

#[test]
fn locked_plans_report_missing_reuse_and_force_for_every_lock_control() {
    let f = Fixture::new();
    let upstream = LoopbackServer::new([], |_| {}).unwrap();
    let controls = [
        ("local", false, plan_flags()),
        ("ci", true, plan_flags()),
        (
            "frozen",
            false,
            RequestFlags {
                frozen: true,
                ..plan_flags()
            },
        ),
        (
            "offline",
            false,
            RequestFlags {
                offline: true,
                ..plan_flags()
            },
        ),
        (
            "no-frozen",
            false,
            RequestFlags {
                no_frozen: true,
                ..plan_flags()
            },
        ),
    ];
    for installed in [false, true] {
        if installed {
            f.install();
        }
        for (control, ci, flags) in controls {
            for force in [false, true] {
                let request = request(RequestFlags { force, ..flags }, ci);
                let before = snapshot(f.owned.root().parent().unwrap());
                let hits = upstream.hits();
                let report = f.plan_report(&request, &upstream).unwrap_or_else(|error| {
                    panic!("{control} installed={installed} force={force}: {error}")
                });
                let action = if force {
                    "re-verify (--force)"
                } else if installed {
                    "reuse"
                } else {
                    "install (missing installation)"
                };
                assert_action(&report, action);
                if installed && !force {
                    let (node, pnpm) = f.installed_trees();
                    assert_installed_paths(&report, &node, &pnpm);
                } else {
                    assert!(!report.contains("Installed: "), "{report}");
                }
                assert_eq!(
                    snapshot(f.owned.root().parent().unwrap()),
                    before,
                    "{control} installed={installed} force={force}"
                );
                assert_eq!(upstream.hits(), hits);
                f.no_execution();
            }
        }
        assert_eq!(
            f.owned.root().join(".turbo").exists(),
            installed,
            "installed={installed}"
        );
    }
    let (node, pnpm) = f.installed_trees();
    let report = f
        .plan_report(&request(plan_flags(), false), &upstream)
        .unwrap();
    assert_eq!(report, f.expected_plan(&node, &pnpm));
    assert_eq!(upstream.hits(), 0);
}

#[test]
fn locked_plan_reports_reuse_while_a_writer_guard_is_held() {
    let f = Fixture::new();
    let upstream = LoopbackServer::new([], |_| {}).unwrap();
    f.install();
    let sources = f.sources();
    let writer = sources.guard().unwrap();
    let before = snapshot(f.owned.root().parent().unwrap());
    let hits = upstream.hits();
    let result = std::thread::scope(|scope| {
        let (send, receive) = std::sync::mpsc::channel();
        let fixture = &f;
        let upstream = &upstream;
        let pending = scope.spawn(move || {
            send.send(fixture.plan_report(&request(plan_flags(), false), upstream))
                .unwrap()
        });
        let result = receive.recv_timeout(Duration::from_secs(5));
        drop(writer);
        pending.join().unwrap();
        result
    });
    let report = result.unwrap().unwrap();
    assert_action(&report, "reuse");
    let (node, pnpm) = f.installed_trees();
    assert_installed_paths(&report, &node, &pnpm);
    assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
    assert_eq!(upstream.hits(), hits);
    f.no_execution();
}

#[test]
fn plan_policy_rejects_missing_locks_force_and_offline_proposals_without_state() {
    let f = Fixture::new();
    fs::remove_file(f.owned.root().join("turbo.lock")).unwrap();
    let upstream = LoopbackServer::new([], |_| {}).unwrap();
    let cases = [
        (
            RequestFlags {
                frozen: true,
                ..plan_flags()
            },
            false,
            "frozen setup requires turbo.lock",
        ),
        (plan_flags(), true, "frozen setup requires turbo.lock"),
        (
            RequestFlags {
                force: true,
                ..plan_flags()
            },
            false,
            "--plan --force reports reinstalls of locked selections",
        ),
        (
            RequestFlags {
                offline: true,
                ..plan_flags()
            },
            false,
            "offline resolution metadata/artifacts are not cached",
        ),
        (
            RequestFlags {
                no_frozen: true,
                update_lock: true,
                offline: true,
                ..plan_flags()
            },
            false,
            "offline resolution metadata/artifacts are not cached",
        ),
    ];
    for (flags, ci, expected) in cases {
        let request = request(flags, ci);
        let before = snapshot(f.owned.root().parent().unwrap());
        let hits = upstream.hits();
        let error = f.plan_report(&request, &upstream).unwrap_err().to_string();
        assert!(error.contains(expected), "{flags:?} ci={ci}: {error}");
        assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
        assert_eq!(upstream.hits(), hits);
        f.no_execution();
        assert!(!f.owned.root().join(".turbo").exists());
    }
    for flags in [
        RequestFlags {
            no_lock: true,
            ..plan_flags()
        },
        RequestFlags {
            no_frozen: true,
            update_lock: true,
            force: true,
            ..plan_flags()
        },
    ] {
        let request = request(flags, false);
        assert!(matches!(
            validate(&request, request.tools_only),
            Err(Error::NotImplemented)
        ));
    }
    let before = snapshot(f.owned.root().parent().unwrap());
    let hits = upstream.hits();
    assert!(matches!(
        SetupRequest::new(
            RequestFlags {
                update_lock: true,
                ..plan_flags()
            },
            true
        ),
        Err(Error::FrozenUpdateLock)
    ));
    assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
    assert_eq!(upstream.hits(), hits);
    assert!(!f.owned.root().join(".turbo").exists());
}

#[test]
fn plan_rejects_drift_of_original_discovery_sources_and_policy_before_reporting() {
    for case in 0..7 {
        let f = Fixture::new();
        let upstream = LoopbackServer::new([], |_| {}).unwrap();
        let discovery = f.discovery();
        let sources = f.sources();
        let request = request(plan_flags(), false);
        let calls = Cell::new(0);
        let edited = RefCell::new(None);
        let dependencies = Dependencies::tools_only();
        let transports = Some(f.transports(upstream.origin()));
        let result = super::report(
            &discovery,
            sources,
            &request,
            &dependencies,
            transports,
            &NoCatalog,
            || {
                calls.set(calls.get() + 1);
                if calls.get() == 2 {
                    let (path, contents) = match case {
                        0 => (f.owned.root().join("turbo.json"), "{}".into()),
                        1 => (
                            f.owned.root().join("turbo.lock"),
                            format!(
                                "{} ",
                                fs::read_to_string(f.owned.root().join("turbo.lock")).unwrap()
                            ),
                        ),
                        2 => (f.owned.root().join(".nvmrc"), "26.0.0".into()),
                        3 => (f.owned.root().join("apps/web/turbo.json"), ENABLED.into()),
                        4 => (
                            f.owned.root().join("apps/web/pnpm-workspace.yaml"),
                            "packages: []".into(),
                        ),
                        5 => (
                            f.owned.root().join("apps/web/.git"),
                            "gitdir: /not-probed".into(),
                        ),
                        _ => (f.owned.root().join("turbo.json"), UNSUPPORTED_SETUP.into()),
                    };
                    fs::write(path, contents).unwrap();
                    *edited.borrow_mut() = Some(snapshot(f.owned.root().parent().unwrap()));
                }
                f.policy()
            },
            &|_| {},
            &SetupSession::new(),
        );
        assert!(result.is_err(), "case {case}");
        assert_eq!(calls.get(), 2, "case {case}");
        assert_eq!(
            snapshot(f.owned.root().parent().unwrap()),
            edited.into_inner().unwrap(),
            "case {case}"
        );
        assert_eq!(upstream.hits(), 0);
        f.no_execution();
    }
}

#[test]
fn describe_pairs_dev_engines_and_labels_multi_part_artifacts() {
    let part = |url: &str, algorithm: &str, digest: &str| json!({"url":url,algorithm:digest,"format":"tar-gz","executables":{}});
    let tool: turborepo_setup::lock::Tool = serde_json::from_value(json!({
        "adapter":"pnpm","version":"12.6.0",
        "declarations":[
            {"file":"package.json","field":"/devEngines/packageManager/name","request":"pnpm"},
            {"file":"package.json","field":"/devEngines/packageManager/version","request":"12.6.0"},
            {"file":"package.json","field":"/devEngines/packageManager/onFail","request":"download"},
        ],
        "installation":{"kind":"managed","artifacts":{
            "macos-arm64":{"native":part("https://n.example/exe.tgz","sha512","aa"),"package":part("https://n.example/pnpm.tgz","sha256","bb")},
            "linux-x64-gnu":{"distribution":part("https://n.example/one.tgz","sha256","cc")},
        }},
    }))
    .unwrap();
    let render = |platform| super::describe("pnpm", &tool, &platform, "reuse", None).join("\n");
    assert_eq!(
        render(Platform::MacosArm64),
        "pnpm 12.6.0: reuse\n\
         \x20 Declaration: package.json#/devEngines/packageManager (pnpm@12.6.0)\n\
         \x20 Declaration: package.json#/devEngines/packageManager/onFail (download)\n\
         \x20 Source (native): https://n.example/exe.tgz\n\
         \x20 SHA-512 (native): aa\n\
         \x20 Source (package): https://n.example/pnpm.tgz\n\
         \x20 SHA-256 (package): bb"
    );
    assert!(
        render(Platform::LinuxX64Gnu)
            .ends_with("\n  Source: https://n.example/one.tgz\n  SHA-256: cc")
    );
}

#[test]
fn damaged_plans_never_change_any_owned_bytes() {
    for case in 0..5 {
        let mut f = Fixture::new();
        let upstream = LoopbackServer::new([], |_| {}).unwrap();
        f.install();
        let (node, pnpm) = f.installed_trees();
        match case {
            0 => turborepo_setup::test_support::damage(&node.join("resource"), "damage"),
            1 => fs::remove_file(pnpm.join("resource")).unwrap(),
            2 => fs::remove_dir_all(f.activation_bin().parent().unwrap()).unwrap(),
            3 => {
                turborepo_setup::test_support::damage(&node.join("resource"), "damage");
                let bin = f.activation_bin();
                fs::remove_file(bin.join("node")).unwrap();
                std::os::unix::fs::symlink(pnpm.join("bin/pnpm.cjs"), bin.join("node")).unwrap();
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
            let request = request(
                RequestFlags {
                    force,
                    ..plan_flags()
                },
                false,
            );
            let action = match case {
                _ if force => "re-verify (--force)",
                2 | 3 => "repair (damaged installation)",
                4 => "repair (installation does not match turbo.lock)",
                _ => "reuse",
            };
            let report = f.plan_report(&request, &upstream).unwrap();
            assert!(
                report.contains(action),
                "case {case} force={force}: {report}"
            );
        }
        assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
        assert_eq!(upstream.hits(), 0);
        f.no_execution();
    }
}

#[test]
fn missing_stale_and_invalid_plan_selections_fail_without_writes_or_traffic() {
    for case in 0..8 {
        let mut f = Fixture::new();
        let upstream = LoopbackServer::new([], |_| {}).unwrap();
        let mut flags = plan_flags();
        match case {
            0 => {
                fs::remove_file(f.owned.root().join("turbo.lock")).unwrap();
                flags.frozen = true;
            }
            1 => {
                fs::write(f.owned.root().join(".nvmrc"), "26.x").unwrap();
                flags.frozen = true;
            }
            2 => {
                f.lock["tools"]["node"]["adapter"] = json!("generic-download");
                f.save_lock();
            }
            3 => {
                f.lock["tools"]["pnpm"]["version"] = json!("11.0.0");
                f.save_lock();
            }
            4 => {
                fs::write(
                    f.owned.root().join("turbo.json"),
                    r#"{"futureFlags":{"experimentalSetup":true},"setup":{}}"#,
                )
                .unwrap();
            }
            5 => {
                let artifacts = f.lock["tools"]["node"]["installation"]["artifacts"]
                    .as_object_mut()
                    .unwrap();
                let value = artifacts.values().next().unwrap().clone();
                artifacts.clear();
                artifacts.insert("windows-x64".into(), value);
                f.save_lock();
            }
            6 => {
                f.lock["tools"]["node"]["installation"]["artifacts"]
                    .as_object_mut()
                    .unwrap()
                    .values_mut()
                    .next()
                    .unwrap()["distribution"]["url"] = json!("https://evil.test/node.tar.gz");
                f.save_lock();
            }
            _ => {
                fs::write(f.owned.root().join("turbo.lock"), "invalid").unwrap();
                let error = Snapshot::capture_with(f.owned.root(), Ecosystems::default())
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("invalid turbo.lock"), "{error}");
                continue;
            }
        }
        let before = snapshot(f.owned.root().parent().unwrap());
        let request = request(flags, false);
        let error = f
            .plan_report(&request, &upstream)
            .expect_err(&format!("case {case}"));
        assert!(!error.to_string().is_empty(), "case {case}");
        if case == 0 {
            assert!(
                error
                    .to_string()
                    .contains("frozen setup requires turbo.lock"),
                "{error}"
            );
        }
        if case == 1 {
            assert!(
                error
                    .to_string()
                    .contains("turbo.lock declarations changed"),
                "{error}"
            );
        }
        assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
        assert_eq_no_traffic(&upstream);
        assert!(!f.owned.root().join(".turbo").exists());
        f.no_execution();
    }
}

fn assert_eq_no_traffic(upstream: &LoopbackServer) {
    assert_eq!(upstream.hits(), 0);
}
