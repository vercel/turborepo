//! Ecosystem-agnostic host-provided tool support via `TURBO_SETUP_HOST_TOOLS`.
//!
//! Managed platforms (Vercel Deployments, Vercel CI, Docker images, Nix, CI
//! matrices) can list canonical tool IDs (`node`, `python`, `go`, `rust`) in
//! `TURBO_SETUP_HOST_TOOLS` so `turbo setup` reuses security-patched runtimes
//! already on `PATH` while still managing package managers (`pnpm`, `yarn`,
//! `npm`, `bun`, `uv`), `additionalTools`, locked dependency installation, and
//! strict managed-run validation.
//!
//! Setup prefers compatible host tools and provisions the others. Once setup
//! records a host tool, managed runs require that exact tool until setup runs
//! again.
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fmt, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use turborepo_tool_install::{Export, Launch, LaunchProgram, ManagedVar, Staging, Tool, VarValue};

use crate::{
    AdapterId,
    go_discovery::GoVersion,
    lock::{Installation, Lock, Platform, Snapshot},
    rust_discovery::Channel,
};

/// Environment variable listing comma-separated canonical tool IDs to supply
/// from the host `PATH` instead of downloading.
pub const HOST_TOOLS_ENV: &str = "TURBO_SETUP_HOST_TOOLS";

/// Supported canonical IDs for `TURBO_SETUP_HOST_TOOLS`.
pub const SUPPORTED_HOST_TOOL_IDS: [&str; 4] = [
    AdapterId::Node.as_str(),
    AdapterId::Python.as_str(),
    AdapterId::Go.as_str(),
    AdapterId::Rust.as_str(),
];

/// Canonical tool IDs that may be provided by the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostTool {
    Node,
    Python,
    Go,
    Rust,
}

impl HostTool {
    pub const ALL: [Self; 4] = [Self::Node, Self::Python, Self::Go, Self::Rust];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Node => AdapterId::Node.as_str(),
            Self::Python => AdapterId::Python.as_str(),
            Self::Go => AdapterId::Go.as_str(),
            Self::Rust => AdapterId::Rust.as_str(),
        }
    }

    pub fn parse(raw: &str) -> Result<Self, Error> {
        match AdapterId::parse(raw) {
            Some(AdapterId::Node) => Ok(Self::Node),
            Some(AdapterId::Python) => Ok(Self::Python),
            Some(AdapterId::Go) => Ok(Self::Go),
            Some(AdapterId::Rust) => Ok(Self::Rust),
            _ => Err(Error::UnknownTool { id: raw.to_owned() }),
        }
    }
}

impl fmt::Display for HostTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "{HOST_TOOLS_ENV} contains non-UTF-8 bytes; set it to a comma-separated list of: node, \
         python, go, rust"
    )]
    InvalidEnv,
    #[error(
        "unknown or unsupported tool {id:?} in {HOST_TOOLS_ENV}; supported host tools are: node, \
         python, go, rust"
    )]
    UnknownTool { id: String },
    #[error(
        "host tool `{tool}` was requested via {HOST_TOOLS_ENV}, but `{binary}` was not found on \
         PATH"
    )]
    Missing {
        tool: HostTool,
        binary: &'static str,
    },
    #[error("failed to probe host `{tool}` at {path}: {reason}")]
    ProbeFailed {
        tool: HostTool,
        path: PathBuf,
        reason: String,
    },
    #[error("host `{tool}` {actual} at {path} is incompatible with this repository ({expected})")]
    Incompatible {
        tool: HostTool,
        actual: String,
        path: PathBuf,
        expected: String,
    },
    #[error(
        "recorded host `{tool}` binary at {path} is no longer available; run turbo setup to \
         revalidate host tools"
    )]
    RecordedMissing { tool: HostTool, path: PathBuf },
    #[error(
        "recorded host `{tool}` at {path} changed version from {recorded} to {actual}; run turbo \
         setup to refresh the environment"
    )]
    RecordedDrifted {
        tool: HostTool,
        path: PathBuf,
        recorded: String,
        actual: String,
    },
    #[error(
        "host `node` at {path} did not report a bundled npm version, but this repository requires \
         npm {expected} (turbo.lock {locked})"
    )]
    MissingBundledNpm {
        expected: String,
        locked: String,
        path: PathBuf,
    },
    #[error(
        "host `node`'s npm at {path} reports {actual}, but this repository requires npm \
         {expected} (turbo.lock {locked})"
    )]
    BundledNpmMismatch {
        actual: String,
        expected: String,
        locked: String,
        path: PathBuf,
    },
    #[error("host `{tool}` is not active in turbo.lock; run turbo setup")]
    InactiveTool { tool: HostTool },
    #[error("host `{tool}` executable path {path} is not valid UTF-8")]
    NonUtf8Path { tool: HostTool, path: PathBuf },
    #[error("invalid host tool selection metadata: {0}")]
    InvalidSelection(String),
}

/// Parsed set of host tools requested via `TURBO_SETUP_HOST_TOOLS`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostToolSet(BTreeSet<HostTool>);

impl HostToolSet {
    pub fn empty() -> Self {
        Self(BTreeSet::new())
    }

    /// Parse `TURBO_SETUP_HOST_TOOLS` from the current process environment.
    /// Unset or empty preserves 100% of existing managed behavior.
    #[allow(clippy::disallowed_methods)]
    pub fn from_env() -> Result<Self, Error> {
        match std::env::var_os(HOST_TOOLS_ENV) {
            None => Ok(Self::empty()),
            Some(raw) => {
                let raw = raw.into_string().map_err(|_| Error::InvalidEnv)?;
                Self::parse(&raw)
            }
        }
    }

    /// Parse a comma-separated list of canonical host tool IDs.
    /// Trims ASCII whitespace, ignores empty entries, and fails fast on unknown
    /// IDs.
    pub fn parse(raw: &str) -> Result<Self, Error> {
        let mut set = BTreeSet::new();
        for entry in raw.split(',') {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                continue;
            }
            set.insert(HostTool::parse(trimmed)?);
        }
        Ok(Self(set))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn contains(&self, tool: HostTool) -> bool {
        self.0.contains(&tool)
    }

    pub fn contains_id(&self, id: &str) -> bool {
        HostTool::parse(id).is_ok_and(|tool| self.0.contains(&tool))
    }

    pub fn iter(&self) -> impl Iterator<Item = HostTool> + '_ {
        self.0.iter().copied()
    }
}

impl FromIterator<HostTool> for HostToolSet {
    fn from_iter<T: IntoIterator<Item = HostTool>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

/// Runtime host-tool request plus the `PATH` to search (injectable for tests).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostToolConfig {
    pub requested: HostToolSet,
    pub path: Option<OsString>,
}

impl HostToolConfig {
    #[allow(clippy::disallowed_methods)]
    pub fn from_env() -> Result<Self, Error> {
        Ok(Self {
            requested: HostToolSet::from_env()?,
            path: std::env::var_os("PATH"),
        })
    }

    pub fn with_path(requested: HostToolSet, path: Option<OsString>) -> Self {
        Self { requested, path }
    }

    pub fn is_empty(&self) -> bool {
        self.requested.is_empty()
    }
}

/// Marker kind serialized into the clone's trust record (`"kind": "host"`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostKind {
    #[default]
    Host,
}

/// One validated host-provided tool recorded in the clone's trust record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostToolRecord {
    pub kind: HostKind,
    pub executable: PathBuf,
    pub version: String,
    /// Version of the npm bundled with a host Node, when `turbo.lock` pins npm
    /// with `Bundled { owner: "node" }`. Checked against the lock so the host
    /// Node cannot run an npm other than the locked one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundled_npm_version: Option<String>,
    /// Every executable exported into `.turbo/bin` for this host tool
    /// (e.g. `node` + bundled `npm`/`npx`, `rustc` + `cargo`, `go` + `gofmt`,
    /// `python` + `python3` + `python3.<minor>`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub executables: BTreeMap<String, PathBuf>,
}

impl HostToolRecord {
    pub fn executable_str(&self) -> Option<&str> {
        self.executable.to_str()
    }

    /// Build the `turborepo-tool-install::Tool` entry for this host tool so
    /// `.turbo/bin` exposes it alongside managed tools and `EnvKey` binds its
    /// exact probed version and executable paths.
    pub fn inventory_tool(&self, id: &str, platform: Platform) -> Result<Tool, Error> {
        let tool_kind = HostTool::parse(id)?;
        let spelling = serde_json::to_value(platform)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .ok_or_else(|| Error::InvalidSelection("unsupported platform spelling".into()))?;
        let mut executables = BTreeMap::new();
        let source_execs = if self.executables.is_empty() {
            BTreeMap::from([(id.to_owned(), self.executable.clone())])
        } else {
            self.executables.clone()
        };
        for (name, path) in &source_execs {
            let path_str = path
                .to_str()
                .ok_or_else(|| Error::NonUtf8Path {
                    tool: tool_kind,
                    path: path.clone(),
                })?
                .to_owned();
            executables.insert(
                name.clone(),
                Export::Launch(Launch {
                    program: LaunchProgram::Host { host: path_str },
                    args: Vec::new(),
                    dyld_fallback: None,
                }),
            );
        }
        let vars = match tool_kind {
            // Host `go` must not auto-download another toolchain; never set
            // `GOROOT` so host `go` uses its own stdlib.
            HostTool::Go => {
                BTreeMap::from([(ManagedVar::Gotoolchain, VarValue::Word("local".into()))])
            }
            // Host `rust` uses the repository's private `CARGO_HOME` for
            // `cargo fetch --locked`, and must NOT set `RUSTUP_TOOLCHAIN` or
            // `RUSTUP_HOME` to an uninstalled managed toolchain.
            HostTool::Rust => BTreeMap::from([(ManagedVar::CargoHome, VarValue::RepoCargoHome)]),
            HostTool::Node | HostTool::Python => BTreeMap::new(),
        };
        let digest_input = serde_json::to_vec(&(
            &self.kind,
            id,
            &self.version,
            &self.bundled_npm_version,
            &self.executable,
            &source_execs,
        ))
        .map_err(|e| Error::InvalidSelection(e.to_string()))?;
        let artifact_sha256 = format!("{:x}", Sha256::digest(&digest_input));
        let staging = Staging::host(&(
            &self.kind,
            id,
            &self.version,
            &self.bundled_npm_version,
            &self.executable,
        ))
        .map_err(|e| Error::InvalidSelection(e.to_string()))?;
        Ok(Tool {
            id: id.to_owned(),
            version: self.version.clone(),
            platform: spelling,
            artifact_sha256,
            executables,
            vars,
            staging,
        })
    }
}

/// Active validated host tools keyed by canonical tool ID (`node`, `python`,
/// `go`, `rust`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostTools(BTreeMap<String, HostToolRecord>);

impl HostTools {
    pub fn empty() -> Self {
        Self(BTreeMap::new())
    }

    pub fn from_map(map: BTreeMap<String, HostToolRecord>) -> Result<Self, Error> {
        for id in map.keys() {
            HostTool::parse(id)?;
        }
        Ok(Self(map))
    }

    pub fn as_map(&self) -> &BTreeMap<String, HostToolRecord> {
        &self.0
    }

    pub fn into_map(self) -> BTreeMap<String, HostToolRecord> {
        self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&HostToolRecord> {
        self.0.get(id)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &HostToolRecord)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v))
    }

    pub fn ids(&self) -> BTreeSet<HostTool> {
        self.0
            .keys()
            .filter_map(|id| HostTool::parse(id).ok())
            .collect()
    }

    /// Re-verify every recorded host tool's binary existence and exact version.
    /// Fails closed if any binary disappeared or changed version.
    pub fn verify_all(&self) -> Result<(), Error> {
        for (id, record) in &self.0 {
            let tool = HostTool::parse(id)?;
            verify_recorded(tool, record)?;
        }
        Ok(())
    }

    /// Validate that every host tool in this set is active in `lock` and
    /// satisfies `lock` and `sources` compatibility constraints.
    pub fn validate_for_lock(&self, sources: &Snapshot, lock: &Lock) -> Result<(), Error> {
        for (id, record) in &self.0 {
            let tool = HostTool::parse(id)?;
            if !lock.tools().contains_key(id) {
                return Err(Error::InactiveTool { tool });
            }
            validate_compatibility(tool, record, sources, lock)?;
        }
        Ok(())
    }
}

/// Probe and validate every tool requested in `config.requested` that is active
/// in `lock`. Tools listed in `TURBO_SETUP_HOST_TOOLS` that are not active for
/// this repository are ignored. Only validated tools replace managed installs.
pub fn probe_active_for_lock(
    sources: &Snapshot,
    lock: &Lock,
    config: &HostToolConfig,
    exclude_dirs: &[PathBuf],
) -> Result<HostTools, Error> {
    if config.requested.is_empty() {
        return Ok(HostTools::empty());
    }
    let mut map = BTreeMap::new();
    for tool in config.requested.iter() {
        if !lock.tools().contains_key(tool.id()) {
            continue;
        }
        let candidate = probe_tool(tool, lock, sources, config.path.as_deref(), exclude_dirs)
            .and_then(|record| {
                validate_compatibility(tool, &record, sources, lock)?;
                Ok(record)
            });
        match candidate {
            Ok(record) => {
                map.insert(tool.id().to_owned(), record);
            }
            Err(
                err @ (Error::Missing { .. }
                | Error::ProbeFailed { .. }
                | Error::Incompatible { .. }
                | Error::MissingBundledNpm { .. }
                | Error::BundledNpmMismatch { .. }),
            ) => {
                turborepo_stdio::stderrln!("Using managed {tool}: {err}");
            }
            Err(err) => return Err(err),
        }
    }
    Ok(HostTools(map))
}

/// Probe a single host tool on `path` (excluding managed `.turbo/bin` / store
/// directories to avoid self-referential lookups).
pub fn probe_tool(
    tool: HostTool,
    lock: &Lock,
    _sources: &Snapshot,
    path: Option<&OsStr>,
    exclude_dirs: &[PathBuf],
) -> Result<HostToolRecord, Error> {
    match tool {
        HostTool::Node => probe_node(lock, path, exclude_dirs),
        HostTool::Python => probe_python(path, exclude_dirs),
        HostTool::Go => probe_go(path, exclude_dirs),
        HostTool::Rust => probe_rust(path, exclude_dirs),
    }
}

fn probe_node(
    lock: &Lock,
    path: Option<&OsStr>,
    exclude_dirs: &[PathBuf],
) -> Result<HostToolRecord, Error> {
    let executable = find_on_path(&["node"], path, exclude_dirs).ok_or(Error::Missing {
        tool: HostTool::Node,
        binary: "node",
    })?;
    let version = probe_node_version(&executable)?;
    let mut executables = BTreeMap::from([("node".to_owned(), executable.clone())]);
    let mut bundled_npm_version = None;
    // If npm is locked as bundled with Node, locate sibling host `npm` (and
    // optional `npx`) so bundled npm commands keep working through `.turbo/bin`,
    // and record the npm that will actually run. `validate_node` checks it
    // against the lock.
    if let Some(npm) = lock.tools().get(AdapterId::Npm.as_str())
        && matches!(npm.installation, Installation::Bundled { ref owner } if owner == AdapterId::Node.as_str())
    {
        let npm_bin =
            find_sibling_or_path(&executable, "npm", path, exclude_dirs).ok_or(Error::Missing {
                tool: HostTool::Node,
                binary: "npm",
            })?;
        bundled_npm_version = Some(probe_npm_version(&npm_bin)?.to_string());
        executables.insert("npm".to_owned(), npm_bin);
        if let Some(npx_bin) = find_sibling_or_path(&executable, "npx", path, exclude_dirs) {
            executables.insert("npx".to_owned(), npx_bin);
        }
    }
    Ok(HostToolRecord {
        kind: HostKind::Host,
        executable,
        version: version.to_string(),
        bundled_npm_version,
        executables,
    })
}

fn probe_python(path: Option<&OsStr>, exclude_dirs: &[PathBuf]) -> Result<HostToolRecord, Error> {
    let candidates: &[&str] = if cfg!(windows) {
        &["python", "python3"]
    } else {
        &["python3", "python"]
    };
    let executable = find_on_path(candidates, path, exclude_dirs).ok_or(Error::Missing {
        tool: HostTool::Python,
        binary: "python3",
    })?;
    let version = probe_python_version(&executable)?;
    let minor_name = format!("python{}.{}", version.major, version.minor);
    let executables = BTreeMap::from([
        ("python".to_owned(), executable.clone()),
        ("python3".to_owned(), executable.clone()),
        (minor_name, executable.clone()),
    ]);
    Ok(HostToolRecord {
        kind: HostKind::Host,
        executable,
        version: version.to_string(),
        bundled_npm_version: None,
        executables,
    })
}

fn probe_go(path: Option<&OsStr>, exclude_dirs: &[PathBuf]) -> Result<HostToolRecord, Error> {
    let executable = find_on_path(&["go"], path, exclude_dirs).ok_or(Error::Missing {
        tool: HostTool::Go,
        binary: "go",
    })?;
    let version = probe_go_version(&executable)?;
    let mut executables = BTreeMap::from([("go".to_owned(), executable.clone())]);
    if let Some(gofmt) = find_sibling_or_path(&executable, "gofmt", path, exclude_dirs) {
        executables.insert("gofmt".to_owned(), gofmt);
    }
    Ok(HostToolRecord {
        kind: HostKind::Host,
        executable,
        version: version.to_string(),
        bundled_npm_version: None,
        executables,
    })
}

fn probe_rust(path: Option<&OsStr>, exclude_dirs: &[PathBuf]) -> Result<HostToolRecord, Error> {
    let rustc = find_on_path(&["rustc"], path, exclude_dirs).ok_or(Error::Missing {
        tool: HostTool::Rust,
        binary: "rustc",
    })?;
    let cargo =
        find_sibling_or_path(&rustc, "cargo", path, exclude_dirs).ok_or(Error::Missing {
            tool: HostTool::Rust,
            binary: "cargo",
        })?;
    let probed = probe_rustc_version(&rustc)?;
    // Verify `cargo` is runnable as well. Like `rustc`, it may be a rustup
    // proxy, so keep it from downloading the repository's pinned toolchain.
    let cargo_out = run_probe_with_env(&cargo, &["--version"], &[("RUSTUP_AUTO_INSTALL", "0")])
        .map_err(|reason| Error::ProbeFailed {
            tool: HostTool::Rust,
            path: cargo.clone(),
            reason,
        })?;
    if !cargo_out.trim_start().starts_with("cargo ") {
        return Err(Error::ProbeFailed {
            tool: HostTool::Rust,
            path: cargo,
            reason: format!("unexpected `cargo --version` output: {}", cargo_out.trim()),
        });
    }
    let mut executables = BTreeMap::from([
        ("rustc".to_owned(), rustc.clone()),
        ("cargo".to_owned(), cargo),
    ]);
    for sibling in [
        "rustdoc",
        "rustfmt",
        "cargo-fmt",
        "cargo-clippy",
        "clippy-driver",
    ] {
        if let Some(bin) = find_sibling(&rustc, sibling) {
            executables.insert(sibling.to_owned(), bin);
        }
    }
    Ok(HostToolRecord {
        kind: HostKind::Host,
        executable: rustc,
        version: probed,
        bundled_npm_version: None,
        executables,
    })
}

/// Re-verify a recorded host tool: every recorded executable must still exist
/// and be runnable, and probing the primary executable must yield the exact
/// recorded version.
pub fn verify_recorded(tool: HostTool, record: &HostToolRecord) -> Result<(), Error> {
    check_executable_present(tool, &record.executable)?;
    for path in record.executables.values() {
        check_executable_present(tool, path)?;
    }
    let actual = match tool {
        HostTool::Node => probe_node_version(&record.executable)?.to_string(),
        HostTool::Python => probe_python_version(&record.executable)?.to_string(),
        HostTool::Go => probe_go_version(&record.executable)?.to_string(),
        HostTool::Rust => probe_rustc_version(&record.executable)?,
    };
    if actual != record.version {
        return Err(Error::RecordedDrifted {
            tool,
            path: record.executable.clone(),
            recorded: record.version.clone(),
            actual,
        });
    }
    // `npm --version` is bundled with Node but is its own binary, so a host npm
    // upgraded in place would otherwise escape re-verification.
    if let Some(recorded) = &record.bundled_npm_version {
        let npm = record
            .executables
            .get("npm")
            .ok_or_else(|| Error::RecordedMissing {
                tool,
                path: record.executable.clone(),
            })?;
        let actual = probe_npm_version(npm)?.to_string();
        if &actual != recorded {
            return Err(Error::RecordedDrifted {
                tool,
                path: npm.clone(),
                recorded: recorded.clone(),
                actual,
            });
        }
    }
    Ok(())
}

fn check_executable_present(tool: HostTool, path: &Path) -> Result<(), Error> {
    let metadata = match fs::metadata(path) {
        Ok(m) => m,
        Err(_) => {
            return Err(Error::RecordedMissing {
                tool,
                path: path.to_owned(),
            });
        }
    };
    if !metadata.is_file() {
        return Err(Error::RecordedMissing {
            tool,
            path: path.to_owned(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(Error::RecordedMissing {
                tool,
                path: path.to_owned(),
            });
        }
    }
    Ok(())
}

/// Validate a probed or recorded host tool against `turbo.lock` and native
/// repository declarations.
pub fn validate_compatibility(
    tool: HostTool,
    record: &HostToolRecord,
    sources: &Snapshot,
    lock: &Lock,
) -> Result<(), Error> {
    match tool {
        HostTool::Node => validate_node(record, sources, lock),
        HostTool::Python => validate_python(record, sources, lock),
        HostTool::Go => validate_go(record, sources, lock),
        HostTool::Rust => validate_rust(record, sources, lock),
    }
}

fn validate_node(record: &HostToolRecord, sources: &Snapshot, lock: &Lock) -> Result<(), Error> {
    let locked = lock
        .tools()
        .get(AdapterId::Node.as_str())
        .ok_or(Error::InactiveTool {
            tool: HostTool::Node,
        })?;
    let locked_version = Version::parse(&locked.version).map_err(|_| {
        Error::InvalidSelection(format!("invalid locked Node version {:?}", locked.version))
    })?;
    let actual = Version::parse(&record.version).map_err(|_| Error::ProbeFailed {
        tool: HostTool::Node,
        path: record.executable.clone(),
        reason: format!("invalid Node version {:?}", record.version),
    })?;
    let requirements = sources
        .node_requirements()
        .map_err(|e| Error::InvalidSelection(e.to_string()))?;
    if !requirements.matches_host_version(&actual, Some(&locked_version)) {
        return Err(Error::Incompatible {
            tool: HostTool::Node,
            actual: actual.to_string(),
            path: record.executable.clone(),
            expected: format!(
                "requires Node major {} (turbo.lock {}) and package.json engines.node if declared",
                locked_version.major, locked_version
            ),
        });
    }
    // A bundled npm is part of the locked Node identity: accepting a host Node
    // in the same major only works if the npm it carries is the locked one.
    if let Some(npm) = lock.tools().get(AdapterId::Npm.as_str())
        && matches!(npm.installation, Installation::Bundled { ref owner } if owner == AdapterId::Node.as_str())
    {
        let expected = Version::parse(&npm.version).map_err(|_| {
            Error::InvalidSelection(format!("invalid locked npm version {:?}", npm.version))
        })?;
        let actual =
            record
                .bundled_npm_version
                .as_deref()
                .ok_or_else(|| Error::MissingBundledNpm {
                    expected: expected.to_string(),
                    locked: npm.version.clone(),
                    path: record.executable.clone(),
                })?;
        let actual = Version::parse(actual).map_err(|_| Error::ProbeFailed {
            tool: HostTool::Node,
            path: record.executable.clone(),
            reason: format!("invalid bundled npm version {actual:?}"),
        })?;
        if actual != expected {
            return Err(Error::BundledNpmMismatch {
                actual: actual.to_string(),
                expected: expected.to_string(),
                locked: npm.version.clone(),
                path: record
                    .executables
                    .get("npm")
                    .cloned()
                    .unwrap_or_else(|| record.executable.clone()),
            });
        }
    }
    Ok(())
}

fn validate_python(record: &HostToolRecord, sources: &Snapshot, lock: &Lock) -> Result<(), Error> {
    let locked = lock
        .tools()
        .get(AdapterId::Python.as_str())
        .ok_or(Error::InactiveTool {
            tool: HostTool::Python,
        })?;
    let locked_version = Version::parse(&locked.version).map_err(|_| {
        Error::InvalidSelection(format!(
            "invalid locked Python version {:?}",
            locked.version
        ))
    })?;
    let actual = Version::parse(&record.version).map_err(|_| Error::ProbeFailed {
        tool: HostTool::Python,
        path: record.executable.clone(),
        reason: format!("invalid Python version {:?}", record.version),
    })?;
    let same_line = actual.pre.is_empty()
        && actual.build.is_empty()
        && actual.major == locked_version.major
        && actual.minor == locked_version.minor;
    let requires_python = sources
        .python_requires_python()
        .map_err(|e| Error::InvalidSelection(e.to_string()))?;
    let satisfies_requires = requires_python
        .as_ref()
        .is_none_or(|req| req.matches(&actual));
    if !same_line || !satisfies_requires {
        let mut expected = format!(
            "requires Python {}.{} (turbo.lock {})",
            locked_version.major, locked_version.minor, locked_version
        );
        if let Some(req) = requires_python {
            expected.push_str(&format!(" and requires-python {}", req.request()));
        }
        return Err(Error::Incompatible {
            tool: HostTool::Python,
            actual: actual.to_string(),
            path: record.executable.clone(),
            expected,
        });
    }
    Ok(())
}

fn validate_go(record: &HostToolRecord, sources: &Snapshot, lock: &Lock) -> Result<(), Error> {
    let locked = lock
        .tools()
        .get(AdapterId::Go.as_str())
        .ok_or(Error::InactiveTool { tool: HostTool::Go })?;
    let locked_version = GoVersion::parse(&locked.version).ok_or_else(|| {
        Error::InvalidSelection(format!("invalid locked Go version {:?}", locked.version))
    })?;
    let actual = GoVersion::parse(&record.version).ok_or_else(|| Error::ProbeFailed {
        tool: HostTool::Go,
        path: record.executable.clone(),
        reason: format!("invalid Go version {:?}", record.version),
    })?;
    let requirements = sources
        .go_requirements()
        .map_err(|e| Error::InvalidSelection(e.to_string()))?;
    let satisfies_minimum = requirements
        .as_ref()
        .is_none_or(|req| actual >= req.minimum());
    if !actual.is_toolchain() || actual.minor() != locked_version.minor() || !satisfies_minimum {
        let mut expected = format!(
            "requires Go 1.{} (turbo.lock {})",
            locked_version.minor(),
            locked_version
        );
        if let Some(req) = requirements {
            expected.push_str(&format!(" and >= go {}", req.minimum()));
        }
        return Err(Error::Incompatible {
            tool: HostTool::Go,
            actual: actual.to_string(),
            path: record.executable.clone(),
            expected,
        });
    }
    Ok(())
}

fn validate_rust(record: &HostToolRecord, sources: &Snapshot, lock: &Lock) -> Result<(), Error> {
    let locked = lock
        .tools()
        .get(AdapterId::Rust.as_str())
        .ok_or(Error::InactiveTool {
            tool: HostTool::Rust,
        })?;
    let version = Version::parse(&record.version).map_err(|_| Error::ProbeFailed {
        tool: HostTool::Rust,
        path: record.executable.clone(),
        reason: format!("invalid Rust version {:?}", record.version),
    })?;
    let toolchain = sources
        .rust_toolchain()
        .map_err(|e| Error::InvalidSelection(e.to_string()))?;
    let msrv = read_cargo_msrv(sources);

    let channel_ok = if let Some(toolchain) = &toolchain {
        match &toolchain.channel {
            Channel::Release(req) => {
                version.pre.is_empty()
                    && parse_rust_release_prefix(req)
                        .is_some_and(|(maj, min)| version.major == maj && version.minor == min)
            }
            Channel::Stable => {
                version.pre.is_empty()
                    && Version::parse(&locked.version).is_ok_and(|locked_v| {
                        version.major == locked_v.major && version.minor >= locked_v.minor
                    })
            }
            Channel::Beta(date) => matches_rust_prerelease(&version, "beta", date.as_deref()),
            Channel::Nightly(date) => matches_rust_prerelease(&version, "nightly", date.as_deref()),
        }
    } else if let Ok(locked_v) = Version::parse(&locked.version) {
        version.pre.is_empty() && version.major == locked_v.major && version.minor == locked_v.minor
    } else {
        false
    };

    let msrv_ok = msrv.as_ref().is_none_or(|min| {
        (version.major, version.minor, version.patch) >= (min.major, min.minor, min.patch)
    });

    if !channel_ok || !msrv_ok {
        let mut expected = format!("turbo.lock rust {}", locked.version);
        if let Some(min) = msrv {
            expected.push_str(&format!(", MSRV >= {min}"));
        }
        return Err(Error::Incompatible {
            tool: HostTool::Rust,
            actual: record.version.clone(),
            path: record.executable.clone(),
            expected,
        });
    }
    Ok(())
}

fn matches_rust_prerelease(version: &Version, channel: &str, date: Option<&str>) -> bool {
    version.pre.as_str().split('.').next() == Some(channel)
        && date.is_none_or(|date| {
            let selected = version.build.as_str().rsplit('.').next();
            selected == Some(format!("{channel}-{date}").as_str())
        })
}

fn read_cargo_msrv(sources: &Snapshot) -> Option<Version> {
    const MAX_CARGO_TOML_BYTES: usize = 1024 * 1024;
    let bytes = sources
        .read_repository_file("Cargo.toml", MAX_CARGO_TOML_BYTES)
        .ok()??;
    parse_cargo_msrv(&bytes)
}

/// Extract `[package] rust-version` or `[workspace.package] rust-version` from
/// a root `Cargo.toml`.
pub fn parse_cargo_msrv(bytes: &[u8]) -> Option<Version> {
    let text = std::str::from_utf8(bytes).ok()?;
    let table: toml::Table = text.parse().ok()?;
    let raw = table
        .get("package")
        .and_then(|t| t.get("rust-version"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            table
                .get("workspace")
                .and_then(|w| w.get("package"))
                .and_then(|p| p.get("rust-version"))
                .and_then(|v| v.as_str())
        })?;
    parse_msrv_version(raw.trim())
}

fn parse_msrv_version(raw: &str) -> Option<Version> {
    let parts: Vec<&str> = raw.split('.').collect();
    match parts.as_slice() {
        [maj, min] => Some(Version::new(maj.parse().ok()?, min.parse().ok()?, 0)),
        [maj, min, patch] => Some(Version::new(
            maj.parse().ok()?,
            min.parse().ok()?,
            patch.parse().ok()?,
        )),
        _ => None,
    }
}

fn parse_rust_release_prefix(raw: &str) -> Option<(u64, u64)> {
    let mut parts = raw.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbedRust {
    pub version: Version,
    pub date: Option<String>,
}

impl ProbedRust {
    pub fn display_version(&self) -> String {
        if !self.version.pre.is_empty()
            && let Some(date) = &self.date
        {
            format!("{}+{date}", self.version)
        } else {
            self.version.to_string()
        }
    }
}

fn run_probe(executable: &Path, args: &[&str]) -> Result<String, String> {
    run_probe_with_env(executable, args, &[])
}

fn run_probe_with_env(
    executable: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Result<String, String> {
    let mut attempts = 0u32;
    let output = loop {
        match Command::new(executable)
            .args(args)
            .envs(envs.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        {
            Ok(output) => break output,
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 5 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(10 * u64::from(attempts)));
            }
            Err(e) => return Err(format!("failed to execute: {e}")),
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "exited with status {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.trim().is_empty() {
        Ok(stdout.into_owned())
    } else {
        Ok(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn probe_node_version(executable: &Path) -> Result<Version, Error> {
    let out = run_probe(executable, &["--version"]).map_err(|reason| Error::ProbeFailed {
        tool: HostTool::Node,
        path: executable.to_owned(),
        reason,
    })?;
    parse_node_version(&out).ok_or_else(|| Error::ProbeFailed {
        tool: HostTool::Node,
        path: executable.to_owned(),
        reason: format!("unexpected `node --version` output: {}", out.trim()),
    })
}

fn probe_python_version(executable: &Path) -> Result<Version, Error> {
    let out = run_probe(executable, &["--version"]).map_err(|reason| Error::ProbeFailed {
        tool: HostTool::Python,
        path: executable.to_owned(),
        reason,
    })?;
    parse_python_version(&out).ok_or_else(|| Error::ProbeFailed {
        tool: HostTool::Python,
        path: executable.to_owned(),
        reason: format!("unexpected `python --version` output: {}", out.trim()),
    })
}

fn probe_npm_version(executable: &Path) -> Result<Version, Error> {
    let out = run_probe(executable, &["--version"]).map_err(|reason| Error::ProbeFailed {
        tool: HostTool::Node,
        path: executable.to_owned(),
        reason,
    })?;
    parse_node_version(&out).ok_or_else(|| Error::ProbeFailed {
        tool: HostTool::Node,
        path: executable.to_owned(),
        reason: format!("unexpected `npm --version` output: {}", out.trim()),
    })
}

fn probe_go_version(executable: &Path) -> Result<GoVersion, Error> {
    // Go's default `GOTOOLCHAIN=auto` lets `go version` switch to (and download)
    // the toolchain named by go.mod/go.work. Probe the host binary itself; the
    // exported tool also pins `GOTOOLCHAIN=local`, so the run matches the probe.
    let out = run_probe_with_env(executable, &["version"], &[("GOTOOLCHAIN", "local")]).map_err(
        |reason| Error::ProbeFailed {
            tool: HostTool::Go,
            path: executable.to_owned(),
            reason,
        },
    )?;
    parse_go_version(&out).ok_or_else(|| Error::ProbeFailed {
        tool: HostTool::Go,
        path: executable.to_owned(),
        reason: format!("unexpected `go version` output: {}", out.trim()),
    })
}

fn probe_rustc_version(executable: &Path) -> Result<String, Error> {
    // A rustup proxy resolves rust-toolchain(.toml) in the repository and, by
    // default, downloads a missing toolchain. Probing the tool the repository
    // selects is right; downloading during a probe is not.
    let probe =
        |args: &[&str]| run_probe_with_env(executable, args, &[("RUSTUP_AUTO_INSTALL", "0")]);
    let out = probe(&["--version", "--verbose"]).map_err(|reason| Error::ProbeFailed {
        tool: HostTool::Rust,
        path: executable.to_owned(),
        reason,
    })?;
    let mut probed = parse_rustc_version(&out).ok_or_else(|| Error::ProbeFailed {
        tool: HostTool::Rust,
        path: executable.to_owned(),
        reason: format!("unexpected `rustc --version` output: {}", out.trim()),
    })?;
    if probed.version.pre.is_empty() {
        return Ok(probed.display_version());
    }
    probed.version.build = semver::BuildMetadata::EMPTY;
    let mut version = probed.display_version();
    // Keep the commit date and rustup distribution separate. Ask this compiler
    // for its sysroot, not a possibly unrelated rustup on PATH.
    if let Some(host) = out.lines().find_map(|line| line.strip_prefix("host: "))
        && let Ok(sysroot) = probe(&["--print", "sysroot"])
        && let Some(channel) = dated_rustup_channel(Path::new(sysroot.trim()), host)
    {
        version.push(if probed.date.is_some() { '.' } else { '+' });
        version.push_str(channel);
    }
    Ok(version)
}

fn dated_rustup_channel<'a>(sysroot: &'a Path, host: &str) -> Option<&'a str> {
    if host.is_empty() || !sysroot.is_absolute() || sysroot.parent()?.file_name()? != "toolchains" {
        return None;
    }
    let channel = sysroot
        .file_name()?
        .to_str()?
        .strip_suffix(host)?
        .strip_suffix('-')?;
    match Channel::parse(channel)? {
        Channel::Nightly(Some(_)) | Channel::Beta(Some(_)) => Some(channel),
        _ => None,
    }
}

pub fn parse_node_version(stdout: &str) -> Option<Version> {
    let line = stdout.lines().next()?.trim();
    let raw = line.strip_prefix('v').unwrap_or(line);
    Version::parse(raw).ok()
}

pub fn parse_python_version(output: &str) -> Option<Version> {
    let line = output.lines().next()?.trim();
    let rest = line.strip_prefix("Python ")?;
    let token = rest.split_whitespace().next()?;
    // Strip trailing `+` (some distro/source builds emit `3.12.8+`).
    let token = token.trim_end_matches('+');
    Version::parse(token).ok()
}

pub fn parse_go_version(stdout: &str) -> Option<GoVersion> {
    let line = stdout.lines().next()?.trim();
    let rest = line.strip_prefix("go version go")?;
    let token = rest.split_whitespace().next()?;
    // Strip optional custom build suffix (e.g. `1.23.6-X:boringcrypto`).
    let token = token.split('-').next()?;
    GoVersion::parse(token).filter(|v| v.is_toolchain())
}

pub fn parse_rustc_version(stdout: &str) -> Option<ProbedRust> {
    let line = stdout.lines().next()?.trim();
    let rest = line.strip_prefix("rustc ")?;
    let mut parts = rest.split_whitespace();
    let ver_token = parts.next()?;
    let version = Version::parse(ver_token).ok()?;
    let date = rest
        .split_once('(')
        .and_then(|(_, paren)| paren.strip_suffix(')'))
        .and_then(|inner| inner.split_whitespace().last())
        .filter(|d| is_iso_date(d))
        .map(str::to_owned);
    Some(ProbedRust { version, date })
}

fn is_iso_date(s: &str) -> bool {
    let bytes = s.as_bytes();
    s.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
}

fn find_on_path(names: &[&str], path: Option<&OsStr>, exclude_dirs: &[PathBuf]) -> Option<PathBuf> {
    let path = path?;
    let canonical_excludes: Vec<PathBuf> = exclude_dirs
        .iter()
        .filter_map(|d| fs::canonicalize(d).ok())
        .collect();
    let filtered: Vec<PathBuf> = std::env::split_paths(path)
        .filter(|dir| {
            if dir.as_os_str().is_empty() {
                return false;
            }
            if let Ok(canon) = fs::canonicalize(dir) {
                !canonical_excludes
                    .iter()
                    .any(|ex| canon == *ex || canon.starts_with(ex))
            } else {
                true
            }
        })
        .collect();
    let joined = std::env::join_paths(filtered).ok()?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    for name in names {
        if let Ok(found) = which::which_in(name, Some(&joined), &cwd) {
            // Keep the symlink path (preserving argv[0] for rustup/python venvs),
            // only making sure the path is absolute.
            let absolute = if found.is_absolute() {
                found
            } else {
                cwd.join(found)
            };
            return Some(absolute);
        }
    }
    None
}

fn find_sibling(primary: &Path, name: &str) -> Option<PathBuf> {
    let dir = primary.parent()?;
    which::which_in(name, Some(dir), dir).ok()
}

fn find_sibling_or_path(
    primary: &Path,
    name: &str,
    path: Option<&OsStr>,
    exclude_dirs: &[PathBuf],
) -> Option<PathBuf> {
    find_sibling(primary, name).or_else(|| find_on_path(&[name], path, exclude_dirs))
}

#[cfg(test)]
mod tests;
