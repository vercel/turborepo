//! Managed execution environment: strict authorization, environment overrides
//! and the portable selected snapshot shared with task execution. Never
//! provisions, downloads, or writes setup state.

use std::{
    borrow::Cow,
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fmt, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use turborepo_env::EnvironmentVariableMap;
use turborepo_repository::toolchain::ProbeEnv;
use turborepo_setup::{
    execution_identity::{ExecutionContext, ExecutionSnapshot, Libc},
    lock::Ecosystems,
};
use turborepo_turbo_json::{FutureFlags, RootConfig, SetupPolicy, ToolPolicy};

use crate::{
    authorization::{self, Authorization},
    trust,
};

/// The captured process environment values managed selection reads: CI
/// classification and the inherited `PATH`.
pub trait HostEnvironment {
    fn is_ci(&self) -> bool;
    fn path(&self) -> Option<&OsStr>;
}

#[derive(Debug)]
pub enum DeclarationsError {
    Path(Box<turbopath::PathError>),
    Config(Box<turborepo_turbo_json::Error>),
}

#[derive(Debug)]
pub enum ManagedError {
    Authorization {
        error: Box<authorization::Error>,
        ci: bool,
        clone_local: bool,
    },
    ReadManagedTools(Box<io::Error>),
    ReadLock(Box<io::Error>),
    Canonicalize(Box<io::Error>),
    RootConfigRequired,
    InvalidDeclarations(DeclarationsError),
    UnsupportedRepository,
    PathEncoding(Box<std::env::JoinPathsError>),
    ManagedPathNotUtf8,
    ManagedVariableNotUtf8,
    SnapshotMismatch,
    UnsupportedHost,
    KernelUnavailable,
    HostLibc(Box<turborepo_platform::LibcError>),
    Execution(Box<turborepo_setup::execution_identity::Error>),
    SetupRequired,
    GenerationChanged,
}

impl fmt::Display for ManagedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Authorization {
                error,
                ci,
                clone_local,
            } => {
                let message = if *clone_local {
                    error.no_lock_guidance()
                } else {
                    error.guidance(*ci)
                };
                f.write_str(&message)
            }
            Self::ReadManagedTools(source) => write!(
                f,
                "cannot read managed tools; run turbo setup --no-lock: {source}"
            ),
            Self::ReadLock(source) => {
                write!(f, "cannot read turbo.lock; run turbo setup: {source}")
            }
            Self::Canonicalize(source) => write!(f, "{source}"),
            Self::RootConfigRequired => f.write_str(
                "managed run requires a root turbo.json or turbo.jsonc; run turbo setup",
            ),
            Self::InvalidDeclarations(source) => write!(
                f,
                "tool declarations are invalid ({source}); fix them, then run turbo setup"
            ),
            Self::UnsupportedRepository => f.write_str(
                "initial managed run supports Node/pnpm JS repositories only; use a supported \
                 setup adapter",
            ),
            Self::PathEncoding(source) => write!(f, "{source}"),
            Self::ManagedPathNotUtf8 => {
                f.write_str("managed PATH is not UTF-8; run from a UTF-8 repository path")
            }
            Self::ManagedVariableNotUtf8 => f.write_str("managed runtime variable is not UTF-8"),
            Self::SnapshotMismatch => {
                f.write_str("managed snapshot and authorized environment disagree; run turbo setup")
            }
            Self::UnsupportedHost => f.write_str("managed run is unsupported on this host"),
            Self::KernelUnavailable => f.write_str("cannot qualify managed host kernel"),
            Self::HostLibc(source) => write!(
                f,
                "cannot classify this Linux host's C library ({source}); managed run requires a \
                 glibc host"
            ),
            Self::Execution(source) => write!(f, "{source}"),
            Self::SetupRequired => f.write_str("run turbo setup"),
            Self::GenerationChanged => f.write_str("setup generation changed; run turbo setup"),
        }
    }
}

impl std::error::Error for ManagedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Authorization { error, .. } => Some(error.as_ref()),
            Self::ReadManagedTools(source)
            | Self::ReadLock(source)
            | Self::Canonicalize(source) => Some(source.as_ref()),
            Self::InvalidDeclarations(source) => Some(source),
            Self::PathEncoding(source) => Some(source.as_ref()),
            Self::HostLibc(source) => Some(source.as_ref()),
            Self::Execution(source) => Some(source.as_ref()),
            _ => None,
        }
    }
}

impl From<turborepo_setup::execution_identity::Error> for ManagedError {
    fn from(error: turborepo_setup::execution_identity::Error) -> Self {
        Self::Execution(Box::new(error))
    }
}

impl fmt::Display for DeclarationsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(source) => write!(f, "{source}"),
            Self::Config(source) => write!(f, "{source}"),
        }
    }
}

impl std::error::Error for DeclarationsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Path(source) => Some(source.as_ref()),
            Self::Config(source) => Some(source.as_ref()),
        }
    }
}

/// Revalidate at actual lookup/probe and process-spawn boundaries. Returned
/// overrides are applied after strict/loose filtering, never to global process
/// environment. A cached map is not fresh installation authority.
pub trait ManagedEnvironment: Send + Sync {
    fn revalidate(&self) -> Result<EnvironmentVariableMap, ManagedError>;

    /// Portable selected execution identity, not local paths or timestamps.
    fn cache_identity(&self) -> &str;
}

/// Construct only after external setup authorization. The pure snapshot is not
/// authority; the environment owner must freshly revalidate at actual use.
pub struct ManagedRun {
    snapshot: ExecutionSnapshot,
    environment: Arc<dyn ManagedEnvironment>,
}

impl ManagedRun {
    pub fn new(
        snapshot: ExecutionSnapshot,
        environment: Arc<dyn ManagedEnvironment>,
    ) -> Result<Self, ManagedError> {
        if snapshot.fingerprint() != environment.cache_identity() {
            return Err(ManagedError::SnapshotMismatch);
        }
        Ok(Self {
            snapshot,
            environment,
        })
    }

    pub fn snapshot(&self) -> &ExecutionSnapshot {
        &self.snapshot
    }

    pub fn revalidate(&self) -> Result<EnvironmentVariableMap, ManagedError> {
        self.environment.revalidate()
    }

    pub fn probe_env(&self) -> Result<ProbeEnv, ManagedError> {
        self.revalidate()
            .map(|overrides| ProbeEnv::from_managed_overrides(overrides.into_inner()))
    }
}

impl ManagedEnvironment for ManagedRun {
    fn revalidate(&self) -> Result<EnvironmentVariableMap, ManagedError> {
        ManagedRun::revalidate(self)
    }

    fn cache_identity(&self) -> &str {
        self.snapshot.fingerprint()
    }
}

pub fn discovery_probes_tools(flags: &FutureFlags) -> bool {
    flags.experimental_setup
        && (flags.experimental_cargo_workspaces
            || flags.experimental_python_workspaces
            || flags.experimental_go_workspaces)
}

/// Effective ecosystem capture policy: the workspace flag is on and the root
/// `setup.tools` policy manages the toolchain's tools.
pub fn ecosystems(flags: &FutureFlags, policy: &SetupPolicy) -> Ecosystems {
    use turborepo_repository::toolchain::ToolchainId;
    let managed = |enabled: bool, id: ToolchainId| {
        flags.experimental_setup
            && enabled
            && policy.toolchain(&id).tools.unwrap_or(ToolPolicy::Managed) == ToolPolicy::Managed
    };
    Ecosystems {
        rust: managed(flags.experimental_cargo_workspaces, ToolchainId::RUST),
        python: managed(flags.experimental_python_workspaces, ToolchainId::PYTHON),
        go: managed(flags.experimental_go_workspaces, ToolchainId::GO),
    }
}

fn root_ecosystems(
    root: &Path,
    config: &Path,
    root_config: Option<&RootConfig>,
) -> Result<Ecosystems, DeclarationsError> {
    let loaded = match root_config.filter(|loaded| loaded.path.as_std_path() == config) {
        Some(loaded) => Some(Cow::Borrowed(loaded)),
        None => {
            let path = |path| {
                turbopath::AbsoluteSystemPath::from_std_path(path)
                    .map_err(|source| DeclarationsError::Path(Box::new(source)))
            };
            RootConfig::read(path(root)?, path(config)?)
                .map_err(|source| DeclarationsError::Config(Box::new(source)))?
                .map(Cow::Owned)
        }
    };
    let (flags, policy) = match loaded.as_deref() {
        Some(loaded) => (loaded.future_flags(), loaded.setup_policy()),
        None => {
            return Ok(ecosystems(&FutureFlags::default(), &SetupPolicy::default()));
        }
    };
    Ok(ecosystems(&flags, policy))
}

pub struct ManagedTools {
    authorization: Authorization,
    snapshot: ExecutionSnapshot,
    inherited_path: Option<OsString>,
    ci: bool,
    clone_local: bool,
}

impl ManagedTools {
    /// A root turbo.lock, or without one this clone's `turbo setup --no-lock`
    /// record, selects managed mode. Either way activation is equally strict
    /// and never downloads. `store` names a fixture's tool store; otherwise
    /// authorization locates the user's.
    pub fn inspect_tools<E: HostEnvironment + ?Sized>(
        root: &Path,
        config: &Path,
        root_config: Option<&RootConfig>,
        enabled: bool,
        store: Option<&Path>,
        env: &E,
        context: impl FnOnce() -> Result<ExecutionContext, ManagedError>,
    ) -> Result<Option<Arc<Self>>, ManagedError> {
        // A lock alone must never change unconfigured-repository behavior.
        if !enabled {
            return Ok(None);
        }
        let clone_local = match std::fs::symlink_metadata(root.join("turbo.lock")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Lock-only leftovers and ordinary repositories stay unmanaged.
                if !trust::records_clone_local(root, store)
                    .map_err(|error| ManagedError::ReadManagedTools(Box::new(error)))?
                {
                    return Ok(None);
                }
                true
            }
            Err(error) => {
                return Err(ManagedError::ReadLock(Box::new(error)));
            }
            Ok(_) => false,
        };
        let canonical = root
            .canonicalize()
            .map_err(|error| ManagedError::Canonicalize(Box::new(error)))?;
        if config
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .as_deref()
            != Some(&canonical)
            || !matches!(
                config.file_name().and_then(|name| name.to_str()),
                Some("turbo.json" | "turbo.jsonc")
            )
        {
            return Err(ManagedError::RootConfigRequired);
        }
        let ci = env.is_ci();
        let explain = |error: authorization::Error| ManagedError::Authorization {
            error: Box::new(error),
            ci,
            clone_local,
        };
        let authorization = if clone_local {
            Authorization::inspect_clone_local(&canonical, store, context()?)
        } else {
            // Same guidance as an invalid declaration in the captured sources.
            let ecosystems = root_ecosystems(&canonical, config, root_config)
                .map_err(ManagedError::InvalidDeclarations)?;
            Authorization::inspect(&canonical, store, context()?, ecosystems)
        }
        .map_err(explain)?;
        let inherited_path = env.path().map(OsStr::to_os_string);
        let snapshot = authorization
            .with_current(|plan, activation| {
                // Validate that the managed PATH and runtime variables encode as
                // UTF-8 at selection time so commands fail before initializing
                // loggers, signals, or servers.
                build_overrides(activation, inherited_path.as_deref())?;
                Ok::<_, ManagedError>(plan.snapshot().clone())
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

    pub fn into_run(self: Arc<Self>) -> Result<Arc<ManagedRun>, ManagedError> {
        Ok(Arc::new(ManagedRun::new(self.snapshot.clone(), self)?))
    }

    /// What `turbo exec` gives a program, from one fresh authorization: the
    /// variables it overrides and the repository's stable bin link, or the
    /// environment's own bin when that link does not name this environment.
    /// Setup skips the link on Windows without symlink permission.
    pub fn activation(&self) -> Result<(EnvironmentVariableMap, PathBuf), ManagedError> {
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
            .map_err(|error| ManagedError::Authorization {
                error: Box::new(error),
                ci: self.ci,
                clone_local: self.clone_local,
            })?
    }

    fn overrides(
        &self,
        activation: &turborepo_tool_install::Activation,
    ) -> Result<EnvironmentVariableMap, ManagedError> {
        build_overrides(activation, self.inherited_path.as_deref())
    }
}

fn build_overrides(
    activation: &turborepo_tool_install::Activation,
    inherited_path: Option<&OsStr>,
) -> Result<EnvironmentVariableMap, ManagedError> {
    let mut overrides = EnvironmentVariableMap::default();
    let path = activation
        .path(inherited_path)
        .map_err(|error| ManagedError::PathEncoding(Box::new(error)))?;
    overrides.insert(
        "PATH".into(),
        path.into_string()
            .map_err(|_| ManagedError::ManagedPathNotUtf8)?,
    );
    for (key, value) in activation.vars() {
        overrides.insert(
            key.clone(),
            value
                .clone()
                .into_string()
                .map_err(|_| ManagedError::ManagedVariableNotUtf8)?,
        );
    }
    Ok(overrides)
}

impl ManagedEnvironment for ManagedTools {
    fn revalidate(&self) -> Result<EnvironmentVariableMap, ManagedError> {
        Ok(self.activation()?.0)
    }

    fn cache_identity(&self) -> &str {
        self.snapshot.fingerprint()
    }
}

/// Conservative native execution identity. No readiness-only/unprobed labels.
/// These initial adapters are supported only on native macOS, glibc Linux and
/// Windows x64. Windows arm64 is unqualified and never borrows x64 artifacts.
pub fn context() -> Result<ExecutionContext, ManagedError> {
    if !cfg!(any(
        target_os = "macos",
        target_os = "linux",
        all(windows, target_arch = "x86_64")
    )) {
        return Err(ManagedError::UnsupportedHost);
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
    let release = kernel_version().ok_or(ManagedError::KernelUnavailable)?;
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
    .map_err(|error| ManagedError::Execution(Box::new(error)))
}

#[cfg(unix)]
fn kernel_version() -> Option<String> {
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut uts) } != 0 {
        return None;
    }
    // SAFETY: `uname` NUL-terminates `release`.
    let release = unsafe { std::ffi::CStr::from_ptr(uts.release.as_ptr()) };
    release.to_str().ok().map(str::to_owned)
}

#[cfg(windows)]
#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlGetVersion(info: *mut OsVersionInfoW) -> i32;
}

#[cfg(windows)]
#[repr(C)]
struct OsVersionInfoW {
    size: u32,
    major: u32,
    minor: u32,
    build: u32,
    platform_id: u32,
    csd_version: [u16; 128],
}

#[cfg(windows)]
fn kernel_version() -> Option<String> {
    let mut info = unsafe { std::mem::zeroed::<OsVersionInfoW>() };
    info.size = std::mem::size_of::<OsVersionInfoW>() as u32;
    let status = unsafe { RtlGetVersion(&mut info) };
    (status >= 0).then(|| format!("{}.{}.{}", info.major, info.minor, info.build))
}

#[cfg(not(any(unix, windows)))]
fn kernel_version() -> Option<String> {
    None
}

/// The host's C library, not the one turbo was built against: released Linux
/// binaries are static musl builds, and they select glibc artifacts on glibc
/// hosts exactly like setup does. The glibc or musl release is the ABI label,
/// so task caches never cross C libraries or their releases.
fn host_libc(
    host: Result<Option<turborepo_platform::Libc>, turborepo_platform::LibcError>,
) -> Result<Libc, ManagedError> {
    match host {
        Ok(None) => Ok(Libc::None),
        Ok(Some(turborepo_platform::Libc::Glibc { version })) => Ok(Libc::Gnu { abi: version }),
        Ok(Some(turborepo_platform::Libc::Musl { version })) => Ok(Libc::Musl { abi: version }),
        Err(error) => Err(ManagedError::HostLibc(Box::new(error))),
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
            super::root_ecosystems(root.as_std_path(), config_path.as_std_path(), Some(&loaded))
                .unwrap();
        assert!(reused.rust);
        assert!(!reused.python);

        // Watch reruns pass `None` and must observe the edited file on disk.
        let reloaded_err =
            super::root_ecosystems(root.as_std_path(), config_path.as_std_path(), None)
                .unwrap_err();
        assert!(!reloaded_err.to_string().is_empty());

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
            super::root_ecosystems(root.as_std_path(), config_path.as_std_path(), None).unwrap();
        assert!(!reloaded.rust);
        assert!(reloaded.python);
    }
}

#[cfg(test)]
mod libc_tests {
    use turborepo_platform::Libc as Host;

    use super::{Libc, context, host_libc};

    #[test]
    fn classified_hosts_select_their_libc_identity_and_unclassified_hosts_fail_closed() {
        let gnu = host_libc(Ok(Some(Host::Glibc {
            version: "2.39".into(),
        })));
        assert_eq!(gnu.unwrap(), Libc::Gnu { abi: "2.39".into() });
        assert_eq!(host_libc(Ok(None)).unwrap(), Libc::None);
        let musl = host_libc(Ok(Some(Host::Musl {
            version: "1.2.5".into(),
        })));
        assert_eq!(
            musl.unwrap(),
            Libc::Musl {
                abi: "1.2.5".into()
            }
        );
        // The real host classification agrees with the execution context.
        if cfg!(target_os = "linux") {
            let context = context();
            match turborepo_platform::host_libc() {
                Ok(Some(_)) => assert!(context.is_ok(), "{context:?}"),
                _ => assert!(context.is_err()),
            }
        }
    }
}
