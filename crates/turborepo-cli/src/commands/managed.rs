//! Exact-root strict activation shared by `turbo run`, `turbo exec` and the
//! commands that discover the repository. No provisioning, HTTP or ancestor
//! inventory search. Never mutates the process environment; callers pass
//! freshly revalidated overrides onto each probe or task `Command`.

use std::{
    borrow::Cow,
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    sync::Arc,
};

use turborepo_run::{EnvironmentVariableMap, ManagedEnvironment, ManagedRun};
use turborepo_setup::{
    execution_identity::{ExecutionContext, ExecutionSnapshot, Libc},
    lock::{self, Ecosystems},
};
use turborepo_shim::capabilities::Requirement;
use turborepo_turbo_json::{FutureFlags, RootConfig, SetupPolicy};

use crate::commands::setup::{
    authorization::{self, Authorization},
    effective, trust,
};

pub(crate) fn validate(base: &crate::commands::CommandBase) -> Result<bool, turborepo_run::Error> {
    Ok(requirement(base)?.is_some())
}

/// [`validate`], reporting what a repository-local CLI must support to run
/// the validated selection.
pub(crate) fn requirement(
    base: &crate::commands::CommandBase,
) -> Result<Option<Requirement>, turborepo_run::Error> {
    Ok(select(base)?.map(|run| peer_requirement(run.snapshot())))
}

fn peer_requirement(snapshot: &ExecutionSnapshot) -> Requirement {
    Requirement::new(
        lock::SCHEMA_VERSION,
        snapshot
            .tools()
            .values()
            .map(|tool| tool.adapter.as_str())
            .chain(snapshot.clone_local().then_some("clone-local"))
            .chain(snapshot.has_host_tools().then_some("host-tools")),
    )
}

/// Whether repository discovery may run a tool that setup manages. Under their
/// workspace flags, Cargo, uv and Go discovery run their toolchains on demand
/// (`cargo metadata`, `uv workspace metadata`, `go env`), so selection comes
/// before any discovery. JavaScript discovery runs no tool, so a
/// JavaScript-only repository needs no managed selection.
pub(crate) fn discovery_probes_tools(flags: &FutureFlags) -> bool {
    flags.experimental_setup
        && (flags.experimental_cargo_workspaces
            || flags.experimental_python_workspaces
            || flags.experimental_go_workspaces)
}

/// Selects managed tools for commands that discover the repository before any
/// discovery runs, matching `turbo run`. Missing, stale or damaged setup fails
/// with `turbo setup` guidance instead of probing tools from the host PATH.
pub(crate) fn select_for_discovery(
    base: &crate::commands::CommandBase,
) -> Result<Option<Arc<ManagedRun>>, turborepo_run::Error> {
    if discovery_probes_tools(&base.opts.future_flags) {
        select(base)
    } else {
        Ok(None)
    }
}

pub(crate) fn select(
    base: &crate::commands::CommandBase,
) -> Result<Option<Arc<ManagedRun>>, turborepo_run::Error> {
    select_tools(base)?
        .map(ManagedTools::into_run)
        .transpose()
        .map_err(turborepo_run::Error::ManagedTools)
}

/// [`select`], keeping the authorized tools for `turbo exec --print-env`.
pub(crate) fn select_tools(
    base: &crate::commands::CommandBase,
) -> Result<Option<Arc<ManagedTools>>, turborepo_run::Error> {
    if !base.opts.future_flags.experimental_setup {
        return Ok(None);
    }
    // A `--no-lock` clone selects Node/npm/pnpm only, like `--no-lock` setup,
    // so it must not probe unprovisioned native tools. turbo.lock mode
    // activates the ecosystems setup captured instead.
    let flags = &base.opts.future_flags;
    let clone_local = || {
        std::fs::symlink_metadata(base.repo_root.join_component("turbo.lock")).is_err()
            && trust::records_clone_local(base.repo_root.as_std_path(), None).unwrap_or(true)
    };
    for (enabled, marker) in [
        (flags.experimental_cargo_workspaces, "Cargo.toml"),
        (flags.experimental_python_workspaces, "pyproject.toml"),
        (flags.experimental_go_workspaces, "go.work"),
        (flags.experimental_go_workspaces, "go.mod"),
    ] {
        if enabled && base.repo_root.join_component(marker).exists() && clone_local() {
            return Err(turborepo_run::Error::ManagedTools(
                "initial managed run supports Node/pnpm JS repositories only; use a supported \
                 setup adapter"
                    .into(),
            ));
        }
    }
    ManagedTools::inspect_tools(
        base.repo_root.as_std_path(),
        base.opts.repo_opts.root_turbo_json_path.as_std_path(),
        base.root_config(),
        true,
        None,
        &base.env,
        context,
    )
    .map_err(turborepo_run::Error::ManagedTools)
}

pub(crate) struct ManagedTools {
    authorization: Authorization,
    snapshot: ExecutionSnapshot,
    inherited_path: Option<OsString>,
    ci: bool,
    clone_local: bool,
}

impl ManagedTools {
    /// [`ManagedTools::inspect_tools`], as a run.
    #[cfg(test)]
    pub(crate) fn inspect(
        root: &Path,
        config: &Path,
        enabled: bool,
        store: Option<&Path>,
        context: impl FnOnce() -> Result<ExecutionContext, String>,
    ) -> Result<Option<Arc<ManagedRun>>, String> {
        Self::inspect_tools(
            root,
            config,
            None,
            enabled,
            store,
            &crate::Env::capture(),
            context,
        )?
        .map(Self::into_run)
        .transpose()
    }

    /// A root turbo.lock, or without one this clone's `turbo setup --no-lock`
    /// record, selects managed mode. Either way
    /// activation is equally strict and never downloads. `store` names a
    /// fixture's tool store; otherwise authorization locates the user's.
    pub(crate) fn inspect_tools(
        root: &Path,
        config: &Path,
        root_config: Option<&RootConfig>,
        enabled: bool,
        store: Option<&Path>,
        env: &crate::Env,
        context: impl FnOnce() -> Result<ExecutionContext, String>,
    ) -> Result<Option<Arc<Self>>, String> {
        // A lock alone must never change unconfigured-repository behavior.
        if !enabled {
            return Ok(None);
        }
        let clone_local = match std::fs::symlink_metadata(root.join("turbo.lock")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Lock-only leftovers and ordinary repositories stay unmanaged.
                if !trust::records_clone_local(root, store).map_err(|e| {
                    format!("cannot read managed tools; run turbo setup --no-lock: {e}")
                })? {
                    return Ok(None);
                }
                true
            }
            Err(error) => return Err(format!("cannot read turbo.lock; run turbo setup: {error}")),
            Ok(_) => false,
        };
        let canonical = root.canonicalize().map_err(|e| e.to_string())?;
        if config
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .as_deref()
            != Some(&canonical)
            || !matches!(
                config.file_name().and_then(|n| n.to_str()),
                Some("turbo.json" | "turbo.jsonc")
            )
        {
            return Err(
                "managed run requires a root turbo.json or turbo.jsonc; run turbo setup".into(),
            );
        }
        let ci = env.ci();
        let explain = |e: authorization::Error| guidance(&e, ci, clone_local);
        let authorization = if clone_local {
            Authorization::inspect_clone_local(&canonical, store, context()?)
        } else {
            // Same guidance as an invalid declaration in the captured sources.
            let ecosystems = ecosystems(&canonical, config, root_config).map_err(|error| {
                format!("tool declarations are invalid ({error}); fix them, then run turbo setup")
            })?;
            Authorization::inspect(&canonical, store, context()?, ecosystems)
        }
        .map_err(explain)?;
        let inherited_path = env.var_os("PATH").map(OsStr::to_os_string);
        let snapshot = authorization
            .with_current(|plan, activation| {
                // Validate that the managed PATH and runtime variables encode as
                // UTF-8 at selection time so commands fail before initializing
                // loggers, signals, or servers.
                build_overrides(activation, inherited_path.as_deref())?;
                Ok::<_, String>(plan.snapshot().clone())
            })
            .map_err(explain)??;
        Ok(Some(Arc::new(Self {
            authorization,
            snapshot,
            inherited_path,
            ci,
            clone_local,
        })))
    }

    fn into_run(self: Arc<Self>) -> Result<Arc<ManagedRun>, String> {
        Ok(Arc::new(ManagedRun::new(self.snapshot.clone(), self)?))
    }

    /// What `turbo exec` gives a program, from one fresh authorization: the
    /// variables it overrides and the repository's stable bin link, or the
    /// environment's own bin when that link does not name this environment.
    /// Setup skips the link on Windows without symlink permission.
    pub(crate) fn activation(&self) -> Result<(EnvironmentVariableMap, PathBuf), String> {
        self.authorization
            .with_current(|_, activation| {
                let (stable, bin) = (activation.stable_bin(), activation.bin());
                let linked = std::fs::canonicalize(stable)
                    .is_ok_and(|stable| std::fs::canonicalize(bin).is_ok_and(|bin| stable == bin));
                Ok((
                    self.overrides(activation)?,
                    if linked { stable } else { bin }.to_owned(),
                ))
            })
            .map_err(|e| guidance(&e, self.ci, self.clone_local))?
    }

    fn overrides(
        &self,
        activation: &turborepo_tool_install::Activation,
    ) -> Result<EnvironmentVariableMap, String> {
        build_overrides(activation, self.inherited_path.as_deref())
    }
}

fn build_overrides(
    activation: &turborepo_tool_install::Activation,
    inherited_path: Option<&OsStr>,
) -> Result<EnvironmentVariableMap, String> {
    let mut overrides = EnvironmentVariableMap::default();
    let path = activation.path(inherited_path).map_err(|e| e.to_string())?;
    overrides.insert(
        "PATH".into(),
        path.into_string().map_err(|_| {
            "managed PATH is not UTF-8; run from a UTF-8 repository path".to_owned()
        })?,
    );
    for (key, value) in activation.vars() {
        overrides.insert(
            key.clone(),
            value
                .clone()
                .into_string()
                .map_err(|_| "managed runtime variable is not UTF-8".to_owned())?,
        );
    }
    Ok(overrides)
}

fn guidance(error: &authorization::Error, ci: bool, clone_local: bool) -> String {
    if clone_local {
        error.no_lock_guidance()
    } else {
        error.guidance(ci)
    }
}

/// Setup's ecosystems from the root configuration's flags and `setup` policy.
/// The snapshot's CAS covers the configuration, so a later edit is drift.
fn ecosystems(
    root: &Path,
    config: &Path,
    root_config: Option<&RootConfig>,
) -> Result<Ecosystems, String> {
    let loaded = match root_config.filter(|loaded| loaded.path.as_std_path() == config) {
        Some(loaded) => Some(Cow::Borrowed(loaded)),
        None => {
            let path = |path| {
                turbopath::AbsoluteSystemPath::from_std_path(path).map_err(|e| e.to_string())
            };
            RootConfig::read(path(root)?, path(config)?)
                .map_err(|e| e.to_string())?
                .map(Cow::Owned)
        }
    };
    let (flags, policy) = match loaded.as_deref() {
        Some(loaded) => (loaded.future_flags(), loaded.setup_policy()),
        None => {
            return Ok(effective::ecosystems(
                &FutureFlags::default(),
                &SetupPolicy::default(),
            ));
        }
    };
    Ok(effective::ecosystems(&flags, policy))
}

impl ManagedEnvironment for ManagedTools {
    fn revalidate(&self) -> Result<EnvironmentVariableMap, String> {
        Ok(self.activation()?.0)
    }

    fn cache_identity(&self) -> &str {
        self.snapshot.fingerprint()
    }
}

/// Conservative native execution identity. No readiness-only/unprobed labels.
/// These initial adapters are supported only on native macOS, glibc Linux and
/// Windows x64. Windows arm64 is unqualified and never borrows x64 artifacts.
pub(crate) fn context() -> Result<ExecutionContext, String> {
    if !cfg!(any(
        target_os = "macos",
        target_os = "linux",
        all(windows, target_arch = "x86_64")
    )) {
        return Err("managed run is unsupported on this host".into());
    }
    let libc = host_libc(turborepo_platform::host_libc())?;
    let mut cpu = BTreeSet::from(["baseline".into()]);
    #[cfg(target_arch = "x86_64")]
    for (name, detected) in [
        ("avx", std::is_x86_feature_detected!("avx")),
        ("avx2", std::is_x86_feature_detected!("avx2")),
        ("avx512f", std::is_x86_feature_detected!("avx512f")),
        ("sse4.2", std::is_x86_feature_detected!("sse4.2")),
    ] {
        if detected {
            cpu.insert(name.into());
        }
    }
    #[cfg(target_arch = "aarch64")]
    for (name, detected) in [
        ("neon", std::arch::is_aarch64_feature_detected!("neon")),
        ("aes", std::arch::is_aarch64_feature_detected!("aes")),
        ("sve", std::arch::is_aarch64_feature_detected!("sve")),
    ] {
        if detected {
            cpu.insert(name.into());
        }
    }
    use sysinfo::SystemExt;
    let system = sysinfo::System::new();
    let release = system
        .kernel_version()
        .ok_or("cannot qualify managed host kernel")?;
    ExecutionContext::new(
        turborepo_platform::Platform::current(),
        libc,
        format!(
            "{}-{}-{release}",
            std::env::consts::ARCH,
            std::env::consts::OS
        ),
        cpu,
    )
    .map_err(|e| e.to_string())
}

/// The host's C library, not the one turbo was built against: released Linux
/// binaries are static musl builds, and they select glibc artifacts on glibc
/// hosts exactly like setup does. The glibc or musl release is the ABI label,
/// so task caches never cross C libraries or their releases.
fn host_libc(
    host: Result<Option<turborepo_platform::Libc>, turborepo_platform::LibcError>,
) -> Result<Libc, String> {
    match host {
        Ok(None) => Ok(Libc::None),
        Ok(Some(turborepo_platform::Libc::Glibc { version })) => Ok(Libc::Gnu { abi: version }),
        Ok(Some(turborepo_platform::Libc::Musl { version })) => Ok(Libc::Musl { abi: version }),
        Err(error) => Err(format!(
            "cannot classify this Linux host's C library ({error}); managed run requires a glibc \
             host"
        )),
    }
}

#[cfg(test)]
mod discovery_tests {
    use turborepo_turbo_json::FutureFlags;

    #[test]
    fn only_setup_with_cargo_python_or_go_discovery_needs_managed_tools() {
        let setup = FutureFlags {
            experimental_setup: true,
            ..Default::default()
        };
        assert!(!super::discovery_probes_tools(&setup));
        for enable in [
            |f: &mut FutureFlags| f.experimental_cargo_workspaces = true,
            |f: &mut FutureFlags| f.experimental_python_workspaces = true,
            |f: &mut FutureFlags| f.experimental_go_workspaces = true,
        ] {
            let mut flags = setup;
            enable(&mut flags);
            assert!(super::discovery_probes_tools(&flags), "{flags:?}");
            flags.experimental_setup = false;
            assert!(!super::discovery_probes_tools(&flags), "{flags:?}");
        }
    }

    #[test]
    fn ecosystems_reuses_matching_root_config_and_reloads_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let config_path = root.join_component("turbo.json");
        let loaded = turborepo_turbo_json::RootConfig::load(
            &root,
            &config_path,
            r#"{
                "futureFlags": {
                    "experimentalSetup": true,
                    "experimentalCargoWorkspaces": true,
                    "experimentalPythonWorkspaces": true
                },
                "setup": {
                    "tools": "managed",
                    "python": { "tools": "skip" }
                }
            }"#,
        )
        .unwrap();

        // Corrupt disk after loading to prove preloaded RootConfig is reused
        // without re-reading disk.
        config_path.create_with_contents("{broken").unwrap();
        let reused =
            super::ecosystems(root.as_std_path(), config_path.as_std_path(), Some(&loaded))
                .unwrap();
        assert!(reused.rust);
        assert!(!reused.python);

        // Watch reruns pass `None` and must observe the edited file on disk.
        let reloaded_err =
            super::ecosystems(root.as_std_path(), config_path.as_std_path(), None).unwrap_err();
        assert!(!reloaded_err.is_empty());

        config_path
            .create_with_contents(
                r#"{
                    "futureFlags": {
                        "experimentalSetup": true,
                        "experimentalPythonWorkspaces": true
                    }
                }"#,
            )
            .unwrap();
        let reloaded =
            super::ecosystems(root.as_std_path(), config_path.as_std_path(), None).unwrap();
        assert!(!reloaded.rust);
        assert!(reloaded.python);
    }
}

#[cfg(test)]
mod libc_tests {
    use turborepo_platform::Libc as Host;

    use super::{Libc, host_libc};

    #[test]
    fn classified_hosts_select_their_libc_identity_and_unclassified_hosts_fail_closed() {
        let gnu = host_libc(Ok(Some(Host::Glibc {
            version: "2.39".into(),
        })));
        assert_eq!(gnu, Ok(Libc::Gnu { abi: "2.39".into() }));
        assert_eq!(host_libc(Ok(None)), Ok(Libc::None));
        let musl = host_libc(Ok(Some(Host::Musl {
            version: "1.2.5".into(),
        })));
        assert_eq!(
            musl,
            Ok(Libc::Musl {
                abi: "1.2.5".into()
            })
        );
        // The real host classification agrees with the execution context.
        if cfg!(target_os = "linux") {
            let context = super::context();
            match turborepo_platform::host_libc() {
                Ok(Some(_)) => assert!(context.is_ok(), "{context:?}"),
                _ => assert!(context.is_err()),
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod requirement_tests {
    use turborepo_platform::{Architecture, OperatingSystem, Platform};
    use turborepo_setup::{
        execution_identity::{ADAPTERS, ExecutionContext, ExecutionSnapshot, Libc},
        lock::{Lock, SCHEMA_VERSION, additional},
    };
    use turborepo_shim::capabilities::{Capabilities, EXPERIMENTAL_LOCK_SCHEMA, FEATURES};

    fn requirement(clone_local: bool) -> Vec<String> {
        let tool = |adapter: &str, version: &str| {
            serde_json::json!({"adapter": adapter, "version": version,
                "declarations": [{"file": "package.json", "field": adapter}],
                "installation": {"kind":"managed","artifacts":{"any":{"distribution":{"url":"https://example.test/tool.tgz","sha256":"a".repeat(64),"format":"tar-gz","executables":{adapter:"bin/tool"}}}}}})
        };
        let lock = serde_json::json!({"schemaVersion": 0, "tools": {
            "node": tool("node", "24.0.0"), "pnpm": tool("pnpm", "10.0.0")}});
        let lock = Lock::parse(&serde_json::to_vec(&lock).unwrap()).unwrap();
        let context = ExecutionContext::new(
            Platform::new(OperatingSystem::Linux, Architecture::X64),
            Libc::Musl {
                abi: "1.2.5".into(),
            },
            "x86_64-linux".into(),
            ["baseline".into()].into(),
        )
        .unwrap();
        let ids = ["node", "pnpm"].map(String::from).into();
        let snapshot = if clone_local {
            ExecutionSnapshot::select_clone_local(&lock, context, &ids).unwrap()
        } else {
            ExecutionSnapshot::select(&lock, context, &ids).unwrap()
        };
        let requirement = super::peer_requirement(&snapshot);
        assert_eq!(requirement.schema(), SCHEMA_VERSION);
        // This build advertises everything it selects: a same-build
        // repository-local turbo is always compatible.
        if super::context().is_ok() {
            assert_eq!(Capabilities::current("v").shortfall(&requirement), None);
        }
        requirement.features().map(String::from).collect()
    }

    #[test]
    fn requirements_name_adapters_and_clone_local_selections() {
        assert_eq!(requirement(false), ["node", "pnpm"]);
        let clone_local = requirement(true);
        assert_eq!(clone_local, ["clone-local", "node", "pnpm"]);
    }

    #[test]
    fn requirements_include_host_tools_only_when_host_tools_are_active() {
        use std::collections::BTreeMap;

        use turborepo_setup::host_tools::{HostKind, HostToolRecord, HostTools};

        let tool = |adapter: &str, version: &str| {
            serde_json::json!({"adapter": adapter, "version": version,
                "declarations": [{"file": "package.json", "field": adapter}],
                "installation": {"kind":"managed","artifacts":{"any":{"distribution":{"url":"https://example.test/tool.tgz","sha256":"a".repeat(64),"format":"tar-gz","executables":{adapter:"bin/tool"}}}}}})
        };
        let lock = serde_json::json!({"schemaVersion": 0, "tools": {
            "node": tool("node", "24.0.0"), "pnpm": tool("pnpm", "10.0.0")}});
        let lock = Lock::parse(&serde_json::to_vec(&lock).unwrap()).unwrap();
        let context = ExecutionContext::new(
            Platform::new(OperatingSystem::Linux, Architecture::X64),
            Libc::Gnu { abi: "2.39".into() },
            "x86_64-linux".into(),
            ["baseline".into()].into(),
        )
        .unwrap();
        let ids = ["node", "pnpm"].map(String::from).into();
        let host = HostTools::from_map(BTreeMap::from([(
            "node".into(),
            HostToolRecord {
                kind: HostKind::Host,
                executable: "/usr/local/bin/node".into(),
                version: "24.9.1".into(),
                bundled_npm_version: None,
                executables: BTreeMap::from([("node".into(), "/usr/local/bin/node".into())]),
            },
        )]))
        .unwrap();
        let snapshot = ExecutionSnapshot::select_with_host(&lock, context, &ids, &host).unwrap();
        let requirement = super::peer_requirement(&snapshot);
        let features: Vec<_> = requirement.features().collect();
        assert_eq!(features, ["host-tools", "node", "pnpm"]);
        if super::context().is_ok() {
            assert_eq!(Capabilities::current("v").shortfall(&requirement), None);
        }
    }

    #[test]
    fn every_selectable_adapter_and_mode_is_advertised_for_the_lock_schema() {
        assert_eq!(EXPERIMENTAL_LOCK_SCHEMA, SCHEMA_VERSION);
        assert!(ADAPTERS.contains(&additional::ADAPTER));
        for name in ADAPTERS.iter().chain(&["clone-local", "host-tools"]) {
            assert!(FEATURES.contains(name), "{name} is not advertised");
        }
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use turborepo_setup::lock::Platform;

    #[test]
    fn only_windows_x64_qualifies_for_managed_execution() {
        let context = super::context();
        if cfg!(target_arch = "x86_64") {
            let platform = context.map(|c| c.artifact_platform());
            assert!(matches!(platform, Ok(Platform::WindowsX64)), "{platform:?}");
        } else {
            assert!(context.is_err());
        }
    }
}
