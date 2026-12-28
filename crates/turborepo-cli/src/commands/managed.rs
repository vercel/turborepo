//! CLI adapter for managed setup selection. The shared implementation lives
//! in `turborepo-setup-engine`; this module supplies configuration context,
//! host capability requirements and test fixtures.

#[cfg(test)]
use std::path::Path;
use std::{ffi::OsStr, sync::Arc};

use turborepo_repository::toolchain::ToolchainId;
use turborepo_run::ManagedRun;
use turborepo_setup_engine::managed::HostEnvironment;
pub(crate) use turborepo_setup_engine::managed::{
    ManagedError, ManagedTools, context, discovery_probes_tools,
};

use crate::commands::setup::trust;

impl HostEnvironment for crate::Env {
    fn is_ci(&self) -> bool {
        self.ci()
    }

    fn path(&self) -> Option<&OsStr> {
        self.var_os("PATH")
    }
}

pub(crate) fn validate(base: &crate::commands::ConfigCtx) -> Result<bool, turborepo_run::Error> {
    Ok(requirement(base)?.is_some())
}

/// [`validate`], reporting what a repository-local CLI must support to run
/// the validated selection.
pub(crate) fn requirement(
    base: &crate::commands::ConfigCtx,
) -> Result<Option<turborepo_shim::capabilities::Requirement>, turborepo_run::Error> {
    Ok(select(base)?.map(|run| peer_requirement(run.snapshot())))
}

fn peer_requirement(
    snapshot: &turborepo_setup::execution_identity::ExecutionSnapshot,
) -> turborepo_shim::capabilities::Requirement {
    turborepo_shim::capabilities::Requirement::new(
        turborepo_setup::lock::SCHEMA_VERSION,
        snapshot
            .tools()
            .values()
            .map(|tool| tool.adapter.as_str())
            .chain(snapshot.clone_local().then_some("clone-local"))
            .chain(snapshot.has_host_tools().then_some("host-tools")),
    )
}

/// Selects managed tools for commands that discover the repository before any
/// discovery runs, matching `turbo run`. Missing, stale or damaged setup fails
/// with `turbo setup` guidance instead of probing tools from the host PATH.
pub(crate) fn select_for_discovery(
    base: &crate::commands::ConfigCtx,
) -> Result<Option<Arc<ManagedRun>>, turborepo_run::Error> {
    if discovery_probes_tools(&base.future_flags()) {
        select(base)
    } else {
        Ok(None)
    }
}

pub(crate) fn select(
    base: &crate::commands::ConfigCtx,
) -> Result<Option<Arc<ManagedRun>>, turborepo_run::Error> {
    select_tools(base)?
        .map(ManagedTools::into_run)
        .transpose()
        .map_err(turborepo_run::Error::ManagedTools)
}

/// [`select`], keeping the authorized tools for `turbo exec --print-env`.
pub(crate) fn select_tools(
    base: &crate::commands::ConfigCtx,
) -> Result<Option<Arc<ManagedTools>>, turborepo_run::Error> {
    if !base.future_flags().experimental_setup {
        return Ok(None);
    }
    // A `--no-lock` clone selects Node/npm/pnpm only, like `--no-lock` setup,
    // so it must not probe unprovisioned native tools. turbo.lock mode
    // activates the ecosystems setup captured instead.
    let flags = base.future_flags();
    let clone_local = || {
        std::fs::symlink_metadata(base.repo_root.join_component("turbo.lock")).is_err()
            && trust::records_clone_local(base.repo_root.as_std_path(), None).unwrap_or(true)
    };
    let enabled = turborepo_ecosystems::registry_from_flags(&flags);
    let has_enabled_native_manifest = turborepo_ecosystems::ecosystem_descriptors()
        .iter()
        .filter(|descriptor| enabled.is_enabled(&descriptor.id()))
        .any(|descriptor| {
            descriptor.defines_root(&base.repo_root)
                || (descriptor.id() == ToolchainId::GO
                    && descriptor.package_manifests().iter().any(|manifest| {
                        base.repo_root.join_component(manifest.file_name()).exists()
                    }))
        });
    if has_enabled_native_manifest && clone_local() {
        return Err(turborepo_run::Error::ManagedTools(
            ManagedError::UnsupportedRepository,
        ));
    }
    ManagedTools::inspect_tools(
        base.repo_root.as_std_path(),
        base.repo_opts().root_turbo_json_path.as_std_path(),
        base.root_config(),
        true,
        None,
        &base.env,
        context,
    )
    .map_err(turborepo_run::Error::ManagedTools)
}

#[cfg(test)]
pub(crate) fn inspect(
    root: &Path,
    config: &Path,
    enabled: bool,
    store: Option<&Path>,
    context: impl FnOnce()
        -> Result<turborepo_setup::execution_identity::ExecutionContext, ManagedError>,
) -> Result<Option<Arc<ManagedRun>>, ManagedError> {
    ManagedTools::inspect_tools(
        root,
        config,
        None,
        enabled,
        store,
        &crate::Env::capture(),
        context,
    )?
    .map(ManagedTools::into_run)
    .transpose()
}

#[cfg(test)]
mod requirement_tests {
    use turborepo_platform::{Architecture, OperatingSystem, Platform};
    use turborepo_setup::{
        AdapterId,
        execution_identity::{ADAPTERS, ExecutionContext, ExecutionSnapshot, Libc},
        lock::{Lock, SCHEMA_VERSION},
    };
    use turborepo_shim::capabilities::{Capabilities, EXPERIMENTAL_LOCK_SCHEMA, FEATURES};

    use super::peer_requirement;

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
        let requirement = peer_requirement(&snapshot);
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
        let requirement = peer_requirement(&snapshot);
        let features: Vec<_> = requirement.features().collect();
        assert_eq!(features, ["host-tools", "node", "pnpm"]);
        if super::context().is_ok() {
            assert_eq!(Capabilities::current("v").shortfall(&requirement), None);
        }
    }

    #[test]
    fn every_selectable_adapter_and_mode_is_advertised_for_the_lock_schema() {
        assert_eq!(EXPERIMENTAL_LOCK_SCHEMA, SCHEMA_VERSION);
        assert!(ADAPTERS.contains(&AdapterId::Artifact));
        for name in ADAPTERS
            .iter()
            .map(|id| id.as_str())
            .chain(["clone-local", "host-tools"])
        {
            assert!(FEATURES.contains(&name), "{name} is not advertised");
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
