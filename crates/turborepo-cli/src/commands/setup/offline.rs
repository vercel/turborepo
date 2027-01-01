//! Offline setup: a trusted lockless repeat when this repository's recorded
//! installation is current, otherwise locked provisioning from trees already
//! in the tool store. Repository inventory alone never authorizes reuse. No
//! resolver or download. Only explicitly requested host tools need discovery.
use turborepo_setup::{
    SetupSession, host_tools::HostToolConfig, source_policy::ToolDownloadPolicy,
};

use super::{
    Error as SetupError, Unsupported,
    authorization::Authorization,
    check,
    output::{Note, ToolOutcome, ToolReport, ToolRow},
    provision,
    root::Discovery,
};

/// The trusted repeat's rows, or `None` when this repository's recorded
/// installation is missing, stale, or damaged. Source, declaration, policy,
/// and storage errors are errors, never `None`.
fn inspect(
    discovery: &Discovery,
    sources: &turborepo_setup::lock::Snapshot,
    host_config: &HostToolConfig,
    transports: Option<&provision::Transports>,
    preflight: impl Fn() -> Result<ToolDownloadPolicy, SetupError>,
    force: bool,
) -> Result<Option<Vec<ToolRow>>, SetupError> {
    let context = check::context()?;
    let root = discovery.snapshot_root()?.as_std_path();
    let inputs = || {
        preflight()?;
        if !discovery.revalidate()? {
            return Err(SetupError::Unsupported(
                Unsupported::DiscoveryChangedDuringOfflineReuse,
            ));
        }
        sources.ensure_current()?;
        Ok::<_, SetupError>(())
    };
    inputs()?;
    let lock = sources.previous_lock().ok_or(SetupError::Unsupported(
        Unsupported::OfflineLockMissingOnline,
    ))?;
    if !lock.matches_native(sources.declarations())? || !sources.matches_additional(lock) {
        return Err(SetupError::Unsupported(
            Unsupported::OfflineDeclarationsChanged,
        ));
    }
    provision::plans(sources, lock)?;
    provision::storage(root)?;
    let fixture = transports.and_then(provision::Transports::tool_store);
    let authorization = match Authorization::inspect_with_host_env(
        root,
        fixture.as_deref(),
        context,
        sources.ecosystems(),
        host_config.requested.clone(),
    ) {
        Ok(authorization) => authorization,
        Err(error) => {
            tracing::debug!("offline setup cannot repeat the recorded installation: {error}");
            return Ok(None);
        }
    };
    let store = super::trust::user_store(fixture.as_deref(), root)?;
    if !host_config.is_empty() {
        let selected = turborepo_setup::host_tools::probe_active_for_lock(
            sources,
            lock,
            host_config,
            &[root.join(".turbo/bin"), store.root().to_owned()],
        )?;
        if &selected != authorization.host_tools() {
            return Ok(None);
        }
    }
    inputs()?;
    provision::storage(root)?;
    let checked = authorization.with_current(|plan, _| {
        store.check(plan.selection())?;
        Ok::<_, turborepo_tool_install::Error>(
            plan.tools()
                .iter()
                .map(|tool| ToolRow {
                    id: tool.id.clone(),
                    version: tool.version.clone(),
                    outcome: if tool.is_host() {
                        ToolOutcome::Host
                    } else if force {
                        ToolOutcome::Reverified
                    } else {
                        ToolOutcome::ReusedTrusted
                    },
                })
                .collect::<Vec<_>>(),
        )
    });
    match checked
        .map_err(|error| error.to_string())
        .and_then(|rows| rows.map_err(|error| error.to_string()))
    {
        Ok(rows) => Ok(Some(rows)),
        Err(reason) => {
            tracing::debug!("offline setup cannot repeat the recorded installation: {reason}");
            Ok(None)
        }
    }
}

/// Trusted reuse touches no tools; the caller reports dependencies, which
/// may still install offline from the native caches.
fn report(rows: Vec<ToolRow>) -> ToolReport {
    ToolReport {
        rows,
        notes: vec![Note::TrustedRepeat],
        ..ToolReport::default()
    }
}

pub(super) fn run(
    discovery: &Discovery,
    sources: turborepo_setup::lock::Snapshot,
    request: super::OfflineProvisionRequest,
    host_config: &HostToolConfig,
    transports: Option<provision::Transports>,
    preflight: impl Fn() -> Result<ToolDownloadPolicy, SetupError>,
    setup: &SetupSession,
) -> Result<ToolReport, SetupError> {
    if let Some(rows) = inspect(
        discovery,
        &sources,
        host_config,
        transports.as_ref(),
        &preflight,
        request.force(),
    )? {
        return Ok(report(rows));
    }
    let lock = sources
        .previous_lock()
        .ok_or(SetupError::Unsupported(Unsupported::OfflineLockMissing))?;
    let root = discovery.snapshot_root()?.as_std_path();
    let fixture = transports
        .as_ref()
        .and_then(provision::Transports::tool_store);
    let store = super::trust::user_store(fixture.as_deref(), root)?;
    let exclude_dirs = vec![root.join(".turbo/bin"), store.root().to_owned()];
    let host_tools = turborepo_setup::host_tools::probe_active_for_lock(
        &sources,
        lock,
        host_config,
        &exclude_dirs,
    )?;
    let tools = provision::plans_with_host(&sources, lock, &host_tools)?.tools();
    let mut missing = Vec::new();
    for tool in &tools {
        if !tool.is_host() && store.sealed_tree(tool)?.is_none() {
            missing.push(tool.id.as_str());
        }
    }
    if !missing.is_empty() {
        return Err(SetupError::OfflineMissing(provision::missing_artifacts(
            lock,
            provision::platform()?,
            &missing,
        )));
    }
    provision::run(
        discovery,
        sources,
        request.into(),
        host_config,
        transports,
        &super::catalog::Resolver,
        preflight,
        &|_| {},
        setup,
    )
}
