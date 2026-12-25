//! Readiness only: re-hashes every installed tree the lock selects, and
//! re-verifies any validated host-provided tools. This is NOT execution
//! authorization.
use turborepo_setup::{
    activation::ActivationPlan,
    execution_identity::{ExecutionContext, Libc},
    host_tools::{HostToolConfig, HostTools},
    lock::{Platform, Snapshot},
    source_policy::ToolDownloadPolicy,
};

use super::{Error, root::Discovery};

pub(super) fn context() -> Result<ExecutionContext, Error> {
    // Share provisioning's qualification: notably no Windows/musl fallback.
    let platform = super::provision::platform()?;
    let libc = match platform {
        Platform::LinuxX64Gnu | Platform::LinuxArm64Gnu => Libc::Gnu { abi: "gnu".into() },
        _ => Libc::None,
    };
    // These labels are for read-only readiness, not runtime ABI/CPU probing or
    // a task-cache identity. Nothing here may authorize or launch a process.
    ExecutionContext::new(
        turborepo_platform::Platform::current(),
        libc,
        "host-readiness".into(),
        ["unprobed".into()].into(),
    )
    .map_err(|_| Error::Unsupported("cannot select setup check host platform"))
}

pub(super) fn run(
    discovery: &Discovery,
    sources: Snapshot,
    host_config: &HostToolConfig,
    dependencies: &super::dependencies::Dependencies,
    tool_store: Option<&std::path::Path>,
    preflight: impl Fn() -> Result<ToolDownloadPolicy, Error>,
) -> Result<i32, Error> {
    let context = context()?;
    preflight()?;
    let root = discovery.snapshot_root()?.as_std_path();
    let Some(lock) = sources.previous_lock() else {
        // Preserve MissingLock / declaration-drift diagnostics before touching the user
        // store.
        let _ = ActivationPlan::captured(&sources, context)?;
        unreachable!("captured requires a lock");
    };
    let existing = super::trust::existing_user_store(tool_store, root)?;
    let recorded = match &existing {
        Some(store) => super::trust::TrustStore::new(store, root)
            .map_err(|source| crate::commands::setup::Error::Io {
                operation: "run",
                source,
            })?
            .current_host_tools()
            .map_err(|source| crate::commands::setup::Error::Io {
                operation: "run",
                source,
            })?,
        None => None,
    };
    let host_tools = if let Some(recorded) = recorded {
        if !host_config.requested.is_empty() {
            super::authorization::check_host_request_matches_recorded(
                &host_config.requested,
                &recorded,
                lock,
            )
            .map_err(|_| {
                Error::Unsupported(
                    "TURBO_SETUP_HOST_TOOLS does not match the tools recorded by turbo setup; run \
                     turbo setup",
                )
            })?;
        }
        recorded.verify_all()?;
        recorded
    } else if !host_config.requested.is_empty() {
        let mut exclude_dirs = vec![root.join(".turbo/bin")];
        if let Some(store) = existing {
            exclude_dirs.push(store.root().to_owned());
        } else if let Some(store) = tool_store {
            exclude_dirs.push(store.to_owned());
        } else if let Ok(default_store) = turborepo_tool_install::UserStore::default_root() {
            exclude_dirs.push(default_store);
        }
        turborepo_setup::host_tools::probe_active_for_lock(
            &sources,
            lock,
            host_config,
            &exclude_dirs,
        )?
    } else {
        HostTools::empty()
    };
    // Keep the original captured sources and their workspace-flag gating.
    let plan = ActivationPlan::captured_with_host(&sources, context, &host_tools)?;
    super::trust::user_store(tool_store, root)?.check(plan.selection())?;
    // Recheck policy as well as original invocation/root and source bytes. Do
    // not recapture discovery after drift or acquire locks.
    preflight()?;
    if !discovery.revalidate()? {
        return Err(Error::Unsupported(
            "setup discovery changed during check; retry turbo setup",
        ));
    }
    sources.ensure_current()?;
    for tool in plan.tools() {
        if let Some(host) = host_tools.get(&tool.id) {
            turborepo_stdio::stdoutln!(
                "{} {}: ready (host: {})",
                tool.id,
                tool.version,
                host.executable.display()
            );
        } else {
            turborepo_stdio::stdoutln!("{} {}: ready", tool.id, tool.version);
        }
    }
    if let Some(npm) = sources
        .previous_lock()
        .and_then(|lock| lock.tools().get("npm"))
        && matches!(
            npm.installation,
            turborepo_setup::lock::Installation::Bundled { .. }
        )
    {
        if host_tools.contains("node") {
            turborepo_stdio::stdoutln!("npm {}: ready (bundled with host Node)", npm.version);
        } else {
            turborepo_stdio::stdoutln!("npm {}: ready (bundled with managed Node)", npm.version);
        }
    }
    // The activation plan above already required turbo.lock. Dependency
    // readiness is never claimed.
    if let Some(lock) = sources.previous_lock() {
        for line in dependencies.check(root, lock)? {
            turborepo_stdio::stdoutln!("{line}");
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspection_context_selects_the_actual_qualified_host() {
        match super::super::provision::platform() {
            Ok(platform) => assert_eq!(context().unwrap().artifact_platform(), platform),
            Err(_) => assert!(context().is_err()),
        }
    }
}
