//! Native Windows parity for `turbo run` through the standalone binary and the
//! installed npm wrapper. Direct turbo receives Ctrl+C as a console control
//! event. Under a package manager with a terminal, the wrapper reads Ctrl+C in
//! raw mode and relays it over its fd 3 pipe instead.
#![cfg(windows)]
#![feature(windows_process_extensions_show_window)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

mod common;

use std::{
    fs,
    io::{Read, Write},
    os::windows::process::CommandExt,
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use common::{
    combined_output,
    process_launcher::{CapturedProcess, Entrypoint, ProcessLauncher},
};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::json;
use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT},
    System::{
        Console::SetConsoleCtrlHandler,
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        Threading::{
            CREATE_NEW_CONSOLE, GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
            QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
        },
    },
};

const TIMEOUT: Duration = Duration::from_secs(30);
const SW_HIDE: u16 = 0;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Launch {
    Standalone,
    Wrapper,
    /// The wrapper with npm's environment, as `npm run` or `npx` starts it.
    /// With a terminal this selects the raw-mode Ctrl+C pipe.
    WrapperUnderNpm,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Terminal {
    /// Piped stdio on a dedicated hidden console that Ctrl+C can target.
    Console,
    /// A ConPTY, where Ctrl+C is a keypress.
    Pty,
}

const CASES: [(Terminal, Launch); 5] = [
    (Terminal::Console, Launch::Standalone),
    (Terminal::Console, Launch::Wrapper),
    (Terminal::Pty, Launch::Standalone),
    (Terminal::Pty, Launch::Wrapper),
    (Terminal::Pty, Launch::WrapperUnderNpm),
];

const TASK: &str = r#"
const fs = require('fs');
if (process.argv[2] !== undefined) {
  console.log('PARITY_STDOUT');
  console.error('PARITY_STDERR');
  process.exit(Number(process.argv[2]));
}
const child = require('child_process').spawn(process.execPath, ['-e',
  "process.on('SIGINT', () => {}); setTimeout(() => process.exit(98), 60000)"],
  { stdio: 'ignore' });
let interrupts = 0;
process.on('SIGINT', () => {
  fs.appendFileSync('interrupts', 'x');
  if (interrupts++) return;
  console.log('parity cleanup start');
  setInterval(() => {
    if (!fs.existsSync('release')) return;
    child.kill();
    fs.writeFileSync('cleanup.done', '');
    console.log('parity cleanup done');
    process.exit(0);
  }, 50);
});
setTimeout(() => { child.kill(); process.exit(99); }, 60000);
// Publish readiness only after the complete PID payload has been written.
fs.writeFileSync('pids.tmp', JSON.stringify([process.pid, child.pid]));
fs.renameSync('pids.tmp', 'pids.json');
setInterval(() => {}, 1000);
"#;

fn repo(root: &Path) {
    fs::write(
        root.join("package.json"),
        json!({
            "name": "windows-parity", "private": true, "packageManager": "npm@10.5.0",
            "scripts": { "dev": "node task.js" }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        root.join("turbo.json"),
        r#"{"tasks":{"dev":{"cache":false,"persistent":true}}}"#,
    )
    .unwrap();
    fs::write(root.join("task.js"), TASK).unwrap();
    common::git(root, &["init", "--quiet"]);
}

fn creation_time(handle: HANDLE) -> Option<u64> {
    let mut created = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = created;
    let mut kernel = created;
    let mut user = created;
    // SAFETY: `handle` is open with `PROCESS_QUERY_LIMITED_INFORMATION`.
    let ok = unsafe { GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) };
    (ok != 0).then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

fn image_name(handle: HANDLE) -> String {
    let mut buffer = [0u16; 512];
    let mut len = buffer.len() as u32;
    // SAFETY: `handle` is open with `PROCESS_QUERY_LIMITED_INFORMATION` and
    // `buffer` holds `len` UTF-16 code units.
    let ok = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut len)
    };
    if ok != 0 {
        String::from_utf16_lossy(&buffer[..len as usize])
    } else {
        String::from("<unknown>")
    }
}

/// Open handles pin process identity, so PID reuse cannot fake a survivor.
struct Tree(Vec<(u32, HANDLE)>);

impl Tree {
    /// The entrypoint and everything below it: the wrapper's native child, the
    /// package manager and its shells, the task, its descendant, and conhosts.
    fn capture(root: u32, required: &[u32]) -> Self {
        let mut table = Vec::new();
        // SAFETY: Plain ToolHelp enumeration into an owned, sized entry.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            assert_ne!(snapshot, INVALID_HANDLE_VALUE);
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut more = Process32FirstW(snapshot, &mut entry);
            while more != 0 {
                table.push((entry.th32ProcessID, entry.th32ParentProcessID));
                more = Process32NextW(snapshot, &mut entry);
            }
            CloseHandle(snapshot);
        }
        let access = PROCESS_SYNCHRONIZE | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION;
        // Open each matched process and verify it was created at or after its
        // parent. Windows does not clear `th32ParentProcessID` when a parent
        // exits, so PID reuse can otherwise sweep unrelated long-lived
        // processes (including runner processes) into `Tree`.
        let mut captured: Vec<(u32, HANDLE, u64)> = Vec::new();
        // SAFETY: Null handles (already exited processes) are skipped.
        let root_handle = unsafe { OpenProcess(access, 0, root) };
        if !root_handle.is_null() {
            if let Some(root_created) = creation_time(root_handle) {
                captured.push((root, root_handle, root_created));
            } else {
                // SAFETY: Owned handle that failed time lookup.
                unsafe { CloseHandle(root_handle) };
            }
        }
        let mut next = 0;
        while let Some(&(parent, _, parent_created)) = captured.get(next) {
            next += 1;
            for &(pid, ppid) in &table {
                if ppid != parent || pid == parent || captured.iter().any(|(p, _, _)| *p == pid) {
                    continue;
                }
                // SAFETY: Null handles (already exited processes) are skipped.
                let handle = unsafe { OpenProcess(access, 0, pid) };
                if handle.is_null() {
                    continue;
                }
                match creation_time(handle) {
                    Some(child_created) if child_created >= parent_created => {
                        captured.push((pid, handle, child_created));
                    }
                    _ => {
                        // SAFETY: Unrelated older process whose dead parent's
                        // PID was reused, or inaccessible process; release it.
                        unsafe { CloseHandle(handle) };
                    }
                }
            }
        }
        let pids: Vec<u32> = captured.iter().map(|(pid, _, _)| *pid).collect();
        for pid in required {
            assert!(
                pids.contains(pid),
                "process {pid} is not below {root}: {pids:?}"
            );
        }
        Self(
            captured
                .into_iter()
                .map(|(pid, handle, _)| (pid, handle))
                .collect(),
        )
    }

    fn assert_gone(self) {
        let start = Instant::now();
        for (pid, handle) in &self.0 {
            let left = TIMEOUT.saturating_sub(start.elapsed()).as_millis() as u32;
            // SAFETY: The handle stays open until drop.
            let waited = unsafe { WaitForSingleObject(*handle, left) };
            assert_ne!(
                waited,
                WAIT_TIMEOUT,
                "process {pid} ({}) outlived the run",
                image_name(*handle)
            );
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        for (_, handle) in self.0.drain(..) {
            // SAFETY: Owned handles. Terminating an exited process is a no-op.
            unsafe {
                TerminateProcess(handle, 1);
                CloseHandle(handle);
            }
        }
    }
}

type Input = Arc<Mutex<Box<dyn Write + Send>>>;

struct Pty {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    // Dropping the master closes the pseudoconsole, which ends the output.
    master: Option<Box<dyn MasterPty + Send>>,
    input: Input,
    output: Arc<Mutex<Vec<u8>>>,
    reader: Option<thread::JoinHandle<()>>,
}

/// Collects output and answers the pseudoconsole's cursor position queries
/// as a terminal would; some conhost versions block output until answered.
fn read_terminal(mut reader: Box<dyn Read + Send>, output: Arc<Mutex<Vec<u8>>>, input: Input) {
    let mut buffer = [0; 4096];
    let mut answered = 0;
    while let Ok(n @ 1..) = reader.read(&mut buffer) {
        let mut output = output.lock().unwrap();
        output.extend_from_slice(&buffer[..n]);
        let asked = output.windows(4).filter(|w| w == b"\x1b[6n").count();
        for _ in answered..asked {
            let mut input = input.lock().unwrap();
            let _ = input.write_all(b"\x1b[1;1R").and_then(|()| input.flush());
        }
        answered = asked;
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        self.master.take();
        if let Some(reader) = self.reader.take()
            && reader.is_finished()
        {
            let _ = reader.join();
        }
    }
}

enum Run {
    Console(Option<CapturedProcess>),
    Pty(Pty),
}

struct Outcome {
    code: i32,
    output: String,
    streams: Option<[String; 2]>,
}

/// Drops terminal control sequences so text checks see what a user reads.
fn plain(text: &[u8]) -> String {
    let text = String::from_utf8_lossy(text);
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' if chars.peek() == Some(&'[') => {
                chars.next();
                while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {}
            }
            '\x1b' if chars.peek() == Some(&']') => {
                while chars.next().is_some_and(|c| c != '\x07') {}
            }
            '\r' => out.push('\n'),
            c => out.push(c),
        }
    }
    out
}

impl Run {
    fn spawn(
        launcher: &ProcessLauncher,
        launch: Launch,
        terminal: Terminal,
        root: &Path,
        args: &[&str],
    ) -> Self {
        let entry = match launch {
            Launch::Standalone => Entrypoint::Standalone,
            Launch::Wrapper | Launch::WrapperUnderNpm => Entrypoint::NpmWrapper,
        };
        let mut command = launcher.command(entry, root);
        command.args(["run", "dev", "--ui=stream"]).args(args);
        if launch == Launch::WrapperUnderNpm {
            command.env("npm_config_user_agent", "npm/10.5.0 node/v22.0.0 win32 x64");
        }
        if terminal == Terminal::Console {
            command
                .creation_flags(CREATE_NEW_CONSOLE)
                .show_window(SW_HIDE);
            return Self::Console(Some(CapturedProcess::spawn(&mut command)));
        }
        let mut builder = CommandBuilder::new(command.get_program());
        builder.args(command.get_args());
        builder.cwd(root);
        for (key, value) in command.get_envs() {
            match value {
                Some(value) => builder.env(key, value),
                None => builder.env_remove(key),
            }
        }
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 40,
                cols: 200,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let child = pair.slave.spawn_command(builder).unwrap();
        drop(pair.slave);
        let output = Arc::new(Mutex::new(Vec::new()));
        let input: Input = Arc::new(Mutex::new(pair.master.take_writer().unwrap()));
        let reader = pair.master.try_clone_reader().unwrap();
        let reader = {
            let (output, input) = (output.clone(), input.clone());
            thread::spawn(move || read_terminal(reader, output, input))
        };
        Self::Pty(Pty {
            child,
            master: Some(pair.master),
            input,
            output,
            reader: Some(reader),
        })
    }

    fn pid(&self) -> u32 {
        match self {
            Self::Console(process) => process.as_ref().unwrap().child.id(),
            Self::Pty(pty) => pty.child.process_id().unwrap(),
        }
    }

    fn exited(&mut self) -> bool {
        match self {
            Self::Console(process) => process
                .as_mut()
                .unwrap()
                .child
                .try_wait()
                .unwrap()
                .is_some(),
            Self::Pty(pty) => pty.child.try_wait().unwrap().is_some(),
        }
    }

    fn fail(&mut self, message: &str) -> ! {
        let output = match self {
            Self::Console(process) => {
                let mut process = process.take().unwrap();
                let _ = Command::new("taskkill")
                    .args(["/T", "/F", "/PID"])
                    .arg(process.child.id().to_string())
                    .output();
                let _ = process.child.kill();
                combined_output(&process.finish(TIMEOUT))
            }
            Self::Pty(pty) => plain(&pty.output.lock().unwrap()),
        };
        panic!("{message}\n{output}");
    }

    fn wait_for(&mut self, marker: &Path) {
        let start = Instant::now();
        while !marker.exists() {
            if self.exited() {
                self.fail(&format!("entrypoint exited before {}", marker.display()));
            }
            if start.elapsed() > TIMEOUT {
                self.fail(&format!("timed out waiting for {}", marker.display()));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn assert_running(&mut self, context: &str) {
        if self.exited() {
            self.fail(&format!("entrypoint exited {context}"));
        }
    }

    fn ctrl_c(&mut self, launcher: &ProcessLauncher) {
        match self {
            Self::Pty(pty) => {
                let mut input = pty.input.lock().unwrap();
                input.write_all(b"\x03").unwrap();
                input.flush().unwrap();
            }
            // Turbo's own helper: attach to the entrypoint's console only and
            // raise a console Ctrl+C there, never in the test runner's console.
            Self::Console(process) => {
                let pid = process.as_ref().unwrap().child.id();
                let status = Command::new(&launcher.standalone)
                    .args(["__internal_windows_ctrl_c", "ctrl_c"])
                    .arg(pid.to_string())
                    .status()
                    .unwrap();
                assert!(status.success(), "failed to raise Ctrl+C for {pid}");
            }
        }
    }

    fn finish(mut self) -> Outcome {
        let start = Instant::now();
        while !self.exited() {
            if start.elapsed() > TIMEOUT {
                self.fail("entrypoint did not exit");
            }
            thread::sleep(Duration::from_millis(50));
        }
        match self {
            Self::Console(mut process) => {
                let output = process.take().unwrap().finish(TIMEOUT);
                Outcome {
                    code: output.status.code().unwrap(),
                    streams: Some(
                        [&output.stdout, &output.stderr]
                            .map(|stream| plain(stream).replace('\n', "")),
                    ),
                    output: plain(combined_output(&output).as_bytes()),
                }
            }
            Self::Pty(mut pty) => {
                let code = pty.child.wait().unwrap().exit_code() as i32;
                pty.master.take();
                let reader = pty.reader.take().unwrap();
                while !reader.is_finished() {
                    assert!(
                        start.elapsed() < TIMEOUT,
                        "pseudoconsole output did not close"
                    );
                    thread::sleep(Duration::from_millis(20));
                }
                reader.join().unwrap();
                let output = plain(&pty.output.lock().unwrap());
                Outcome {
                    code,
                    output,
                    streams: None,
                }
            }
        }
    }
}

/// Starts the blocked task and returns once it and its descendant run. With
/// `handoff`, the repository installs `turbo`, so the entrypoint hands off to
/// that local CLI.
fn start(
    launcher: &ProcessLauncher,
    launch: Launch,
    terminal: Terminal,
    handoff: bool,
    args: &[&str],
) -> (tempfile::TempDir, Run, Tree) {
    // CI runners can start tests with Ctrl+C ignored, a state every child
    // inherits that hides console Ctrl+C from turbo and its tasks. Restore the
    // interactive default. Nothing here signals this process's own console.
    // SAFETY: Changes only this process's inheritable Ctrl+C disposition.
    unsafe { SetConsoleCtrlHandler(None, 0) };
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path());
    if handoff {
        ProcessLauncher::install_package(dir.path(), &launcher.standalone);
    }
    let mut run = Run::spawn(launcher, launch, terminal, dir.path(), args);
    let pids = dir.path().join("pids.json");
    run.wait_for(&pids);
    let [task, descendant]: [u32; 2] =
        serde_json::from_str(&fs::read_to_string(pids).unwrap()).unwrap();
    let tree = Tree::capture(run.pid(), &[task, descendant]);
    (dir, run, tree)
}

/// The pipe path synthesizes a Ctrl+C in each task's own console. The
/// console path never needs to, because tasks share the user's console.
fn assert_delivery_path(output: &str, launch: Launch, terminal: Terminal) {
    let pipe = launch == Launch::WrapperUnderNpm && terminal == Terminal::Pty;
    assert_eq!(
        output.contains("generated console Ctrl-C for child console"),
        pipe,
        "{launch:?} {terminal:?} took the wrong Ctrl+C path\n{output}"
    );
}

#[test]
fn exit_status_and_output_streams_match() {
    let launcher = ProcessLauncher::new();
    for terminal in [Terminal::Console, Terminal::Pty] {
        let mut results = Vec::new();
        for launch in [Launch::Standalone, Launch::Wrapper, Launch::WrapperUnderNpm] {
            eprintln!("case: {launch:?} {terminal:?}");
            let dir = tempfile::tempdir().unwrap();
            repo(dir.path());
            // Arguments after `--` reach the task script, which exits with 3.
            let outcome =
                Run::spawn(&launcher, launch, terminal, dir.path(), &["--", "3"]).finish();
            let context = format!("{launch:?} {terminal:?}\n{}", outcome.output);
            assert_eq!(outcome.code, 3, "{context}");
            for marker in ["PARITY_STDOUT", "PARITY_STDERR"] {
                assert!(outcome.output.contains(marker), "{context}");
            }
            let streams = outcome.streams.map(|streams| {
                streams.map(|stream| {
                    ["PARITY_STDOUT", "PARITY_STDERR"].map(|marker| stream.contains(marker))
                })
            });
            results.push((outcome.code, streams));
        }
        assert!(
            results.windows(2).all(|pair| pair[0] == pair[1]),
            "{terminal:?}: {results:?}"
        );
    }
}

#[test]
fn first_ctrl_c_waits_for_one_graceful_cleanup() {
    let launcher = ProcessLauncher::new();
    for (terminal, launch) in CASES {
        eprintln!("case: {launch:?} {terminal:?}");
        let (dir, mut run, tree) = start(&launcher, launch, terminal, false, &["-vv"]);
        run.ctrl_c(&launcher);
        run.wait_for(&dir.path().join("interrupts"));
        // A duplicated delivery would reach the task twice or force kill it.
        thread::sleep(Duration::from_millis(500));
        run.assert_running("while cleanup was blocked");
        fs::write(dir.path().join("release"), "").unwrap();
        let outcome = run.finish();
        let context = format!("{launch:?} {terminal:?}\n{}", outcome.output);
        assert_eq!(outcome.code, 0, "{context}");
        assert_eq!(
            fs::read(dir.path().join("interrupts")).unwrap(),
            b"x",
            "{context}"
        );
        assert!(dir.path().join("cleanup.done").exists(), "{context}");
        assert!(!outcome.output.contains("Force killed"), "{context}");
        assert_delivery_path(&outcome.output, launch, terminal);
        tree.assert_gone();
    }
}

#[test]
fn second_ctrl_c_force_kills_without_orphans() {
    let launcher = ProcessLauncher::new();
    for (terminal, launch) in CASES {
        eprintln!("case: {launch:?} {terminal:?}");
        let (dir, mut run, tree) = start(&launcher, launch, terminal, false, &[]);
        run.ctrl_c(&launcher);
        run.wait_for(&dir.path().join("interrupts"));
        run.assert_running("before the second Ctrl+C");
        run.ctrl_c(&launcher);
        let outcome = run.finish();
        let context = format!("{launch:?} {terminal:?}\n{}", outcome.output);
        assert_eq!(outcome.code, 0, "{context}");
        assert!(
            outcome.output.contains("Force killed Turborepo tasks"),
            "{context}"
        );
        assert!(!dir.path().join("cleanup.done").exists(), "{context}");
        tree.assert_gone();
    }
}

/// Windows has no SIGTERM: a supervisor terminates the entrypoint process.
/// Job objects must still take the whole task tree down with it, including a
/// repository-local CLI that the entrypoint handed off to.
#[test]
fn terminating_the_entrypoint_leaves_no_orphans() {
    let launcher = ProcessLauncher::new();
    for handoff in [false, true] {
        for launch in [Launch::Standalone, Launch::Wrapper] {
            eprintln!("case: {launch:?} handoff={handoff}");
            let (_dir, mut run, tree) =
                start(&launcher, launch, Terminal::Console, handoff, &["-vv"]);
            let Run::Console(Some(process)) = &mut run else {
                unreachable!()
            };
            process.child.kill().unwrap();
            let outcome = run.finish();
            let context = format!("{launch:?} handoff={handoff}\n{}", outcome.output);
            assert_eq!(outcome.code, 1, "{context}");
            let handed_off = outcome.output.contains("Running local turbo binary in");
            assert_eq!(handed_off, handoff, "{context}");
            tree.assert_gone();
        }
    }
}
