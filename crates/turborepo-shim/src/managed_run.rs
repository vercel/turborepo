//! Capability-based selection only. Root metadata and run dispatch are
//! consumers.
#![allow(clippy::disallowed_methods)]

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::fd::AsRawFd;
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::{
    io::Read,
    process::{Child, Command, Stdio},
    thread,
    time::Instant,
};

use miette::Diagnostic;
use thiserror::Error;

use crate::capabilities::{Capabilities, Requirement};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::capabilities::{MAX_RESPONSE_BYTES, QUERY_FLAG};

const QUERY_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, PartialEq, Eq)]
pub enum Selection {
    Global,
    Local(PathBuf),
}

#[derive(Debug, Error, Diagnostic)]
#[error("{cli} cannot run {requirement}: {reason}")]
#[diagnostic(help(
    "Upgrade the repository's turbo dependency to a version that supports these managed tools, \
     then reinstall dependencies. An installed repository-local turbo is never replaced by the \
     global CLI or downloaded implicitly."
))]
pub struct Error {
    cli: String,
    local: Option<PathBuf>,
    requirement: Requirement,
    reason: String,
}

impl Error {
    fn new(requirement: &Requirement, local: Option<&Path>, reason: String) -> Self {
        Self {
            cli: match local {
                Some(path) => format!("repository-local turbo at {}", path.display()),
                None => "global CLI".to_owned(),
            },
            local: local.map(Path::to_owned),
            requirement: requirement.clone(),
            reason,
        }
    }

    /// Names a pin by the version its package declares, as users know it.
    pub fn declared(mut self, version: &str) -> Self {
        if let Some(path) = &self.local {
            self.cli = format!("repository-local turbo {version} at {}", path.display());
        }
        self
    }
}

/// Caller must first validate the exact-root managed selection that
/// `requirement` describes. This selector does not validate tools,
/// declarations or installations itself. `local` is an already resolved
/// native binary, not an npm launcher or runner. Only an actually
/// absent/uninstalled pin is `None`. Resolution failures for an installed pin
/// must not be converted to absence by the caller.
pub fn select(
    requirement: &Requirement,
    global: &Capabilities,
    local: Option<&Path>,
) -> Result<Selection, Error> {
    select_with(requirement, global, local, |binary| {
        probe(binary, QUERY_TIMEOUT)
    })
}

fn select_with<F>(
    requirement: &Requirement,
    global: &Capabilities,
    local: Option<&Path>,
    probe_peer: F,
) -> Result<Selection, Error>
where
    F: FnOnce(&Path) -> Result<Capabilities, &'static str>,
{
    let Some(local) = local else {
        return require(requirement, global, None).map(|()| Selection::Global);
    };
    let fail = |reason: String| Error::new(requirement, Some(local), reason);
    let binary = fs::canonicalize(local)
        .map_err(|err| fail(format!("its native binary cannot be resolved: {err}")))?;
    let is_self = std::env::current_exe()
        .ok()
        .and_then(|p| fs::canonicalize(p).ok())
        == Some(binary.clone());
    let peer = if is_self {
        global.clone()
    } else {
        probe_peer(&binary)
            .map_err(|reason| fail(format!("it does not report managed-run support ({reason})")))?
    };
    require(requirement, &peer, Some(local))?;
    Ok(Selection::Local(binary))
}

fn require(
    requirement: &Requirement,
    capabilities: &Capabilities,
    local: Option<&Path>,
) -> Result<(), Error> {
    match capabilities.shortfall(requirement) {
        None => Ok(()),
        Some(reason) => Err(Error::new(requirement, local, reason)),
    }
}

/// Keep the root unreaped until group cleanup: its PID cannot be recycled even
/// when it exits before descendants close the pipes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Query {
    child: Child,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for Query {
    fn drop(&mut self) {
        // We created this group with process_group(0). The unreaped root still
        // reserves its identity, so this cannot kill a recycled process group.
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exited(child: &Child) -> Result<Option<bool>, &'static str> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // WNOWAIT observes completion without releasing the PID/group identity.
    if unsafe {
        libc::waitid(
            libc::P_PID,
            child.id() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    } != 0
    {
        return Err("capability process wait failed");
    }
    #[cfg(target_os = "macos")]
    let (pid, status) = (info.si_pid, info.si_status);
    #[cfg(target_os = "linux")]
    let (pid, status) = unsafe { (info.si_pid(), info.si_status()) };
    Ok((pid != 0).then_some(info.si_code == libc::CLD_EXITED && status == 0))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn probe(_binary: &Path, _timeout: Duration) -> Result<Capabilities, &'static str> {
    Err(
        "non-self native capability probing is not qualified on this platform; no pin \
         substitution is permitted",
    )
}

/// Ends the whole query job on every exit path. The job forbids breakaway, so
/// descendants holding the pipes die with it and the readers finish.
#[cfg(windows)]
struct Query {
    child: Child,
    job: turborepo_process::JobObject,
}

#[cfg(windows)]
impl Drop for Query {
    fn drop(&mut self) {
        let _ = self.job.terminate();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Anonymous pipes cannot be nonblocking on Windows, so bounded reader
/// threads report each stream while this thread enforces the deadline.
#[cfg(windows)]
fn probe(binary: &Path, timeout: Duration) -> Result<Capabilities, &'static str> {
    use std::{
        os::windows::{io::AsRawHandle, process::CommandExt},
        sync::mpsc::{self, RecvTimeoutError},
    };
    // Suspended until it is in the job, so no descendant can start outside it.
    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    let job = turborepo_process::JobObject::new()
        .map_err(|_| "capability query could not be contained")?;
    let child = query_command(binary)?
        .creation_flags(CREATE_SUSPENDED)
        .spawn()
        .map_err(|_| "capability query could not start")?;
    let mut query = Query { child, job };
    let handle = query.child.as_raw_handle();
    if !query.job.assign_suspended_process(handle).unwrap_or(false) {
        return Err("capability query could not be contained");
    }
    let (sender, receiver) = mpsc::channel();
    let stdout = query.child.stdout.take().ok_or("missing stdout pipe")?;
    let stderr = query.child.stderr.take().ok_or("missing stderr pipe")?;
    for (is_stdout, pipe, limit) in [
        (
            true,
            Box::new(stdout) as Box<dyn Read + Send>,
            MAX_RESPONSE_BYTES + 1,
        ),
        (false, Box::new(stderr), 1),
    ] {
        let sender = sender.clone();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let read = pipe.take(limit as u64).read_to_end(&mut bytes);
            let _ = sender.send((is_stdout, read.map(|_| bytes)));
        });
    }
    let record = |(is_stdout, read): (bool, std::io::Result<Vec<u8>>),
                  output: &mut Option<Vec<u8>>|
     -> Result<(), &'static str> {
        let bytes = read.map_err(|_| "capability output read failed")?;
        if is_stdout && bytes.len() > MAX_RESPONSE_BYTES {
            return Err("capability response exceeded its byte limit");
        }
        if !is_stdout && !bytes.is_empty() {
            return Err("capability query wrote unexpected stderr");
        }
        if is_stdout {
            *output = Some(bytes);
        }
        Ok(())
    };
    let deadline = Instant::now() + timeout;
    let (mut output, mut received) = (None, 0);
    // Descendants inherit the pipes even with null stdio, so the query ends
    // when its root exits: ending the job then closes every inherited copy.
    let status = loop {
        while let Ok(message) = receiver.try_recv() {
            record(message, &mut output)?;
            received += 1;
        }
        match query.child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => return Err("capability query timed out"),
            Err(_) => return Err("capability process wait failed"),
        }
    };
    if !status.success() {
        return Err("capability query exited unsuccessfully");
    }
    query
        .job
        .terminate()
        .map_err(|_| "capability query could not be contained")?;
    while received < 2 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(remaining.max(Duration::from_millis(250))) {
            Ok(message) => record(message, &mut output)?,
            Err(RecvTimeoutError::Timeout) => return Err("capability query timed out"),
            Err(RecvTimeoutError::Disconnected) => return Err("capability output read failed"),
        }
        received += 1;
    }
    Capabilities::parse(&output.ok_or("capability output read failed")?)
        .map_err(|_| "capability response is malformed or uses an unsupported ABI")
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn query_command(binary: &Path) -> Result<Command, &'static str> {
    let mut command = Command::new(binary);
    command
        .arg(QUERY_FLAG)
        .current_dir(binary.parent().ok_or("native binary has no parent")?)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, _) in std::env::vars_os() {
        // Windows variable names are case-insensitive.
        let name = if cfg!(windows) {
            key.to_string_lossy().to_ascii_uppercase()
        } else {
            key.to_string_lossy().into_owned()
        };
        if name.starts_with("TURBO_")
            || name.starts_with("__TURBO_")
            || matches!(
                name.as_ref(),
                "AI_AGENT" | "CLAUDECODE" | "CODEX_THREAD_ID" | "NODE_OPTIONS" | "NODE_PATH"
            )
        {
            command.env_remove(key);
        }
    }
    command
        .env("DO_NOT_TRACK", "1")
        .env("TURBO_TELEMETRY_DISABLED", "1")
        .env("TURBO_NO_UPDATE_NOTIFIER", "1")
        .env("TURBO_GLOBAL_WARNING_DISABLED", "1")
        .env("TURBO_DOWNLOAD_LOCAL_ENABLED", "0");
    Ok(command)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn probe(binary: &Path, timeout: Duration) -> Result<Capabilities, &'static str> {
    let mut command = query_command(binary)?;
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut attempts = 0u32;
    let child = loop {
        match command.spawn() {
            Ok(child) => break child,
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 5 => {
                attempts += 1;
                thread::sleep(Duration::from_millis(10 * u64::from(attempts)));
            }
            Err(_) => return Err("capability query could not start"),
        }
    };
    let mut query = Query { child };
    let mut stdout = query.child.stdout.take().ok_or("missing stdout pipe")?;
    let mut stderr = query.child.stderr.take().ok_or("missing stderr pipe")?;
    for fd in [stdout.as_raw_fd(), stderr.as_raw_fd()] {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err("could not configure nonblocking capability pipes");
        }
    }
    let started = Instant::now();
    let mut status = None;
    let mut output = Vec::new();
    let mut errors = Vec::new();
    let (mut stdout_closed, mut stderr_closed) = (false, false);
    loop {
        if !stdout_closed {
            stdout_closed = drain(&mut stdout, &mut output, MAX_RESPONSE_BYTES + 1)?;
        }
        if output.len() > MAX_RESPONSE_BYTES {
            return Err("capability response exceeded its byte limit");
        }
        if !stderr_closed {
            stderr_closed = drain(&mut stderr, &mut errors, 1)?;
        }
        if !errors.is_empty() {
            return Err("capability query wrote unexpected stderr");
        }
        if status.is_none() {
            status = exited(&query.child)?;
        }
        if let Some(status) = status
            && stderr_closed
            && stdout_closed
        {
            if !status {
                return Err("capability query exited unsuccessfully");
            }
            return Capabilities::parse(&output)
                .map_err(|_| "capability response is malformed or uses an unsupported ABI");
        }
        if started.elapsed() >= timeout {
            return Err("capability query timed out");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn drain(reader: &mut impl Read, bytes: &mut Vec<u8>, limit: usize) -> Result<bool, &'static str> {
    let mut buffer = [0; 512];
    while bytes.len() < limit {
        let count = buffer.len().min(limit - bytes.len());
        match reader.read(&mut buffer[..count]) {
            Ok(0) => return Ok(true),
            Ok(n) => bytes.extend_from_slice(&buffer[..n]),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(false);
            }
            Err(_) => return Err("capability output read failed"),
        }
    }
    Ok(false)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use std::{borrow::Cow, cell::Cell};

    use super::*;

    #[derive(Clone, Copy, Debug)]
    enum RequirementFixture {
        NodeAndPnpm,
        CloneLocalNodeAndPnpm,
        Schema1Node,
    }

    impl RequirementFixture {
        fn build(self) -> Requirement {
            match self {
                Self::NodeAndPnpm => Requirement::new(0, ["node", "pnpm"]),
                Self::CloneLocalNodeAndPnpm => Requirement::new(0, ["clone-local", "node", "pnpm"]),
                Self::Schema1Node => Requirement::new(1, ["node"]),
            }
        }

        fn schema_label(self) -> &'static str {
            match self {
                Self::NodeAndPnpm | Self::CloneLocalNodeAndPnpm => "schema 0",
                Self::Schema1Node => "schema 1",
            }
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum GlobalFixture {
        Unsupported,
        LegacySchema0,
    }

    impl GlobalFixture {
        fn build(self) -> Capabilities {
            match self {
                Self::Unsupported => Capabilities::unsupported("9999.0.0"),
                Self::LegacySchema0 => Capabilities::parse(
                    br#"{"abiVersion":1,"cliVersion":"synthetic-global","managedRunSchemas":[0]}"#,
                )
                .unwrap(),
            }
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum PeerFixture {
        LegacySchema0,
        LegacySchema1,
        PrelaunchCompatible,
        EmptySchemas,
        WrongPrelaunchSchema,
        MissingPnpm,
        MissingCloneLocal,
        WrongTarget,
        ProbeTimedOut,
    }

    impl PeerFixture {
        fn host_target() -> String {
            let arch = match std::env::consts::ARCH {
                "aarch64" => "arm64",
                _ => "x64",
            };
            format!("{}-{arch}", std::env::consts::OS)
        }

        const WRONG_TARGET: &'static str = if cfg!(all(windows, target_arch = "aarch64")) {
            "linux-x64"
        } else {
            "windows-arm64"
        };

        fn prelaunch(schema: u32, target: Option<&str>, features: &str) -> Capabilities {
            let host = Self::host_target();
            let raw = format!(
                r#"{{"abiVersion":1,"cliVersion":"9999.0.0","managedRunSchemas":[],"experimentalSetup":{{"lockSchema":{schema},"target":"{}","features":[{features}]}}}}"#,
                target.unwrap_or(&host)
            );
            Capabilities::parse(raw.as_bytes()).unwrap()
        }

        fn probe(self) -> Result<Capabilities, &'static str> {
            match self {
                Self::LegacySchema0 => Ok(Capabilities::parse(
                    br#"{"abiVersion":1,"cliVersion":"old-build-label","managedRunSchemas":[0]}"#,
                )
                .unwrap()),
                Self::LegacySchema1 => Ok(Capabilities::parse(
                    br#"{"abiVersion":1,"cliVersion":"9999.0.0","managedRunSchemas":[1]}"#,
                )
                .unwrap()),
                Self::PrelaunchCompatible => Ok(Self::prelaunch(
                    0,
                    None,
                    r#""clone-local","future-adapter","node","pnpm""#,
                )),
                Self::EmptySchemas => Ok(Capabilities::parse(
                    br#"{"abiVersion":1,"cliVersion":"9999.0.0","managedRunSchemas":[]}"#,
                )
                .unwrap()),
                Self::WrongPrelaunchSchema => Ok(Self::prelaunch(1, None, r#""node","pnpm""#)),
                Self::MissingPnpm => Ok(Self::prelaunch(0, None, r#""node""#)),
                Self::MissingCloneLocal => Ok(Self::prelaunch(0, None, r#""node","pnpm""#)),
                Self::WrongTarget => Ok(Self::prelaunch(
                    0,
                    Some(Self::WRONG_TARGET),
                    r#""node","pnpm""#,
                )),
                Self::ProbeTimedOut => Err("capability query timed out"),
            }
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum PinFixture {
        Absent,
        SelfBinary,
        MissingPath,
        Peer(PeerFixture),
    }

    enum ExpectedSelection {
        Global,
        LocalSelf,
        LocalPeer,
        GlobalError(&'static str),
        LocalError {
            fragment: Cow<'static, str>,
            version: Option<&'static str>,
        },
    }

    struct SelectionCase {
        name: &'static str,
        requirement: RequirementFixture,
        global: GlobalFixture,
        pin: PinFixture,
        expected: ExpectedSelection,
    }

    #[test]
    fn selection_cases_cover_pin_availability_fallback_and_declared_errors() {
        let temp = tempfile::tempdir().unwrap();
        let peer_path = temp.path().join("peer-turbo");
        fs::write(&peer_path, b"fixture").unwrap();
        let canonical_peer = fs::canonicalize(&peer_path).unwrap();
        let missing_path = temp.path().join("unresolvable-installed-pin");
        let self_path = std::env::current_exe().unwrap();
        let canonical_self = fs::canonicalize(&self_path).unwrap();

        let cases = [
            SelectionCase {
                name: "absent pin accepts compatible global",
                requirement: RequirementFixture::NodeAndPnpm,
                global: GlobalFixture::LegacySchema0,
                pin: PinFixture::Absent,
                expected: ExpectedSelection::Global,
            },
            SelectionCase {
                name: "absent pin rejects unsupported global",
                requirement: RequirementFixture::NodeAndPnpm,
                global: GlobalFixture::Unsupported,
                pin: PinFixture::Absent,
                expected: ExpectedSelection::GlobalError("does not support managed runs"),
            },
            SelectionCase {
                name: "absent pin rejects global missing required schema",
                requirement: RequirementFixture::Schema1Node,
                global: GlobalFixture::LegacySchema0,
                pin: PinFixture::Absent,
                expected: ExpectedSelection::GlobalError("does not support managed runs"),
            },
            SelectionCase {
                name: "compatible legacy peer beats unsupported global",
                requirement: RequirementFixture::NodeAndPnpm,
                global: GlobalFixture::Unsupported,
                pin: PinFixture::Peer(PeerFixture::LegacySchema0),
                expected: ExpectedSelection::LocalPeer,
            },
            SelectionCase {
                name: "compatible prelaunch peer beats unsupported global",
                requirement: RequirementFixture::CloneLocalNodeAndPnpm,
                global: GlobalFixture::Unsupported,
                pin: PinFixture::Peer(PeerFixture::PrelaunchCompatible),
                expected: ExpectedSelection::LocalPeer,
            },
            SelectionCase {
                name: "compatible schema 1 peer beats unsupported global",
                requirement: RequirementFixture::Schema1Node,
                global: GlobalFixture::Unsupported,
                pin: PinFixture::Peer(PeerFixture::LegacySchema1),
                expected: ExpectedSelection::LocalPeer,
            },
            SelectionCase {
                name: "self pin uses compatible global without probing",
                requirement: RequirementFixture::NodeAndPnpm,
                global: GlobalFixture::LegacySchema0,
                pin: PinFixture::SelfBinary,
                expected: ExpectedSelection::LocalSelf,
            },
            SelectionCase {
                name: "self pin rejects unsupported global without probing",
                requirement: RequirementFixture::NodeAndPnpm,
                global: GlobalFixture::Unsupported,
                pin: PinFixture::SelfBinary,
                expected: ExpectedSelection::LocalError {
                    fragment: Cow::Borrowed("does not support managed runs"),
                    version: Some("9999.0.0"),
                },
            },
            SelectionCase {
                name: "unresolvable pin never falls back to compatible global",
                requirement: RequirementFixture::NodeAndPnpm,
                global: GlobalFixture::LegacySchema0,
                pin: PinFixture::MissingPath,
                expected: ExpectedSelection::LocalError {
                    fragment: Cow::Borrowed("cannot be resolved"),
                    version: None,
                },
            },
            SelectionCase {
                name: "peer with empty schemas never falls back to compatible global",
                requirement: RequirementFixture::NodeAndPnpm,
                global: GlobalFixture::LegacySchema0,
                pin: PinFixture::Peer(PeerFixture::EmptySchemas),
                expected: ExpectedSelection::LocalError {
                    fragment: Cow::Borrowed("does not support managed runs"),
                    version: Some("9999.0.0"),
                },
            },
            SelectionCase {
                name: "peer with wrong legacy schema never falls back to compatible global",
                requirement: RequirementFixture::NodeAndPnpm,
                global: GlobalFixture::LegacySchema0,
                pin: PinFixture::Peer(PeerFixture::LegacySchema1),
                expected: ExpectedSelection::LocalError {
                    fragment: Cow::Borrowed("does not support managed runs"),
                    version: Some("9999.0.0"),
                },
            },
            SelectionCase {
                name: "peer with wrong prelaunch schema isolates schema shortfall",
                requirement: RequirementFixture::NodeAndPnpm,
                global: GlobalFixture::LegacySchema0,
                pin: PinFixture::Peer(PeerFixture::WrongPrelaunchSchema),
                expected: ExpectedSelection::LocalError {
                    fragment: Cow::Borrowed("not 0"),
                    version: Some("9999.0.0"),
                },
            },
            SelectionCase {
                name: "peer missing pnpm isolates feature shortfall",
                requirement: RequirementFixture::NodeAndPnpm,
                global: GlobalFixture::LegacySchema0,
                pin: PinFixture::Peer(PeerFixture::MissingPnpm),
                expected: ExpectedSelection::LocalError {
                    fragment: Cow::Borrowed("support for pnpm"),
                    version: Some("9999.0.0"),
                },
            },
            SelectionCase {
                name: "peer missing clone-local isolates clone-local shortfall",
                requirement: RequirementFixture::CloneLocalNodeAndPnpm,
                global: GlobalFixture::LegacySchema0,
                pin: PinFixture::Peer(PeerFixture::MissingCloneLocal),
                expected: ExpectedSelection::LocalError {
                    fragment: Cow::Borrowed("support for clone-local"),
                    version: Some("9999.0.0"),
                },
            },
            SelectionCase {
                name: "peer for wrong target names exact mismatched target",
                requirement: RequirementFixture::NodeAndPnpm,
                global: GlobalFixture::LegacySchema0,
                pin: PinFixture::Peer(PeerFixture::WrongTarget),
                expected: ExpectedSelection::LocalError {
                    fragment: Cow::Owned(format!("built for {}", PeerFixture::WRONG_TARGET)),
                    version: Some("9999.0.0"),
                },
            },
            SelectionCase {
                name: "timed out peer probe never falls back to compatible global",
                requirement: RequirementFixture::NodeAndPnpm,
                global: GlobalFixture::LegacySchema0,
                pin: PinFixture::Peer(PeerFixture::ProbeTimedOut),
                expected: ExpectedSelection::LocalError {
                    fragment: Cow::Borrowed("capability query timed out"),
                    version: None,
                },
            },
        ];

        for case in cases {
            let requirement = case.requirement.build();
            let global = case.global.build();
            let probe_calls = Cell::new(0usize);
            let local_path = match case.pin {
                PinFixture::Absent => None,
                PinFixture::SelfBinary => Some(self_path.as_path()),
                PinFixture::MissingPath => Some(missing_path.as_path()),
                PinFixture::Peer(_) => Some(peer_path.as_path()),
            };
            let result = select_with(&requirement, &global, local_path, |binary| {
                probe_calls.set(probe_calls.get() + 1);
                assert_eq!(binary, canonical_peer, "{}", case.name);
                match case.pin {
                    PinFixture::Peer(peer) => peer.probe(),
                    _ => unreachable!("only non-self installed peers invoke probe"),
                }
            });

            let expected_probes = usize::from(matches!(case.pin, PinFixture::Peer(_)));
            assert_eq!(probe_calls.get(), expected_probes, "{}", case.name);

            match case.expected {
                ExpectedSelection::Global => {
                    assert_eq!(result.unwrap(), Selection::Global, "{}", case.name);
                }
                ExpectedSelection::LocalSelf => {
                    assert_eq!(
                        result.unwrap(),
                        Selection::Local(canonical_self.clone()),
                        "{}",
                        case.name
                    );
                }
                ExpectedSelection::LocalPeer => {
                    assert_eq!(
                        result.unwrap(),
                        Selection::Local(canonical_peer.clone()),
                        "{}",
                        case.name
                    );
                }
                ExpectedSelection::GlobalError(fragment) => {
                    let err = result.unwrap_err();
                    let plain = err.to_string();
                    assert!(
                        plain.contains("global CLI")
                            && plain.contains(case.requirement.schema_label())
                            && plain.contains(global.cli_version())
                            && plain.contains(fragment),
                        "{}: {plain}",
                        case.name
                    );
                    assert_eq!(err.declared("9.9.9").to_string(), plain, "{}", case.name);
                }
                ExpectedSelection::LocalError { fragment, version } => {
                    let err = result.unwrap_err();
                    let plain = err.to_string();
                    assert!(
                        plain.contains("repository-local turbo at")
                            && plain.contains(case.requirement.schema_label())
                            && plain.contains(fragment.as_ref()),
                        "{}: {plain}",
                        case.name
                    );
                    if let Some(version) = version {
                        assert!(plain.contains(version), "{}: {plain}", case.name);
                    }
                    assert!(
                        err.declared("9.9.9")
                            .to_string()
                            .contains("repository-local turbo 9.9.9 at"),
                        "{}: {plain}",
                        case.name
                    );
                }
            }
        }
    }

    #[test]
    fn self_pin_satisfies_current_capabilities_without_probing() {
        let binary = std::env::current_exe().unwrap();
        let canonical = fs::canonicalize(&binary).unwrap();
        let every = Requirement::new(0, ["clone-local", "go", "node"]);
        let current = Capabilities::current("current");
        let probed = Cell::new(false);
        let result = select_with(&every, &current, Some(&binary), |_| {
            probed.set(true);
            Err("must not probe self")
        });
        assert!(!probed.get());
        if cfg!(any(
            target_os = "macos",
            target_os = "linux",
            all(windows, target_arch = "x86_64")
        )) {
            assert_eq!(result.unwrap(), Selection::Local(canonical));
        }
    }
}
