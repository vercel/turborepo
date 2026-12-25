//! Windows store ownership: nobody but this user, SYSTEM and Administrators
//! may be able to change what a seal vouches for.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![allow(clippy::disallowed_methods)]

use std::{
    cell::Cell,
    io::{BufRead, BufReader, Read, Write},
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    process::{Command, Stdio},
    ptr::null,
    sync::mpsc::{self, RecvTimeoutError::Disconnected},
    time::Duration,
};

use windows_sys::Win32::{
    Foundation::*,
    System::{JobObjects::*, Threading::*},
};

use super::*;

/// Users may modify, as a shared cache directory under `C:\` grants them.
const USERS_MODIFY: &[&str] = &["/grant", "*S-1-5-32-545:(OI)(CI)(M)"];
const USERS_MODIFY_FILE: &[&str] = &["/grant", "*S-1-5-32-545:(M)"];

fn icacls(path: &Path, args: &[&str]) {
    let output = Command::new("icacls")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn tool() -> Tool {
    Tool {
        id: "tool".into(),
        version: "1.2.3".into(),
        platform: "windows-x86_64".into(),
        artifact_sha256: "a".repeat(64),
        executables: BTreeMap::from([("tool".into(), "bin/tool.exe".into())]),
        vars: Default::default(),
        staging: Staging::new("fixture", 1, &()).unwrap(),
    }
}

fn populate(root: &Path) -> Result<(), Error> {
    let io = |source| crate::Error::Io {
        operation: "populate",
        source,
    };
    fs::create_dir(root.join("bin")).map_err(io)?;
    let system = std::env::var_os("SystemRoot").expect("SystemRoot");
    fs::copy(
        Path::new(&system).join("System32").join("whoami.exe"),
        root.join("bin").join("tool.exe"),
    )
    .map_err(io)?;
    fs::write(root.join("resource"), "resource").map_err(io)?;
    Ok(())
}

struct Fixture {
    _home: tempfile::TempDir,
    _outside: tempfile::TempDir,
    repo: tempfile::TempDir,
    store: UserStore,
}

fn fixture() -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let store = UserStore::at(&home.path().join("store"), outside.path()).unwrap();
    Fixture {
        _home: home,
        _outside: outside,
        repo: tempfile::tempdir().unwrap(),
        store,
    }
}

fn ensure(f: &Fixture, reuse: Reuse, staged: &Cell<usize>) -> Ensured {
    let selection = Selection::new(vec![tool()]).unwrap();
    f.store
        .begin_setup(f.repo.path(), reuse)
        .unwrap()
        .ensure(
            &selection,
            |_, root| {
                staged.set(staged.get() + 1);
                populate(root)
            },
            |_| Ok(()),
        )
        .unwrap()
}

fn canonical_repo(f: &Fixture) -> PathBuf {
    fs::canonicalize(f.repo.path()).unwrap()
}

/// What the additional-tool adapter selects for an archive whose `probe.exe`
/// works only beside its `data.txt`, as `zig.exe` works only beside `lib`.
fn archive_tool() -> Tool {
    let in_place = "bin/probe.exe".into();
    Tool {
        id: "probe".into(),
        executables: BTreeMap::from([("probe".into(), Export::InPlace { in_place })]),
        ..tool()
    }
}

/// Installs `tool` alone and returns its environment's `bin`.
fn install(f: &Fixture, tool: Tool) -> PathBuf {
    let selection = Selection::new(vec![tool]).unwrap();
    let stage = |_: &Tool, root: &Path| {
        let io = |source| crate::Error::Io {
            operation: "install",
            source,
        };
        populate(root)?;
        fs::write(root.join("bin").join("probe.exe"), IN_PLACE_PROBE).map_err(io)?;
        fs::write(root.join("bin").join("data.txt"), "data").map_err(io)?;
        fs::write(root.join("bin").join("helper.cmd"), "@exit /b 0\r\n").map_err(io)?;
        Ok(())
    };
    let session = f.store.begin_setup(f.repo.path(), Reuse::Sealed).unwrap();
    let ensured = session.ensure(&selection, stage, |_| Ok(())).unwrap();
    let activation = f.store.activate(&canonical_repo(f), &ensured.env).unwrap();
    activation.bin().to_path_buf()
}

#[test]
fn an_archive_executable_runs_from_its_own_tree() {
    let f = fixture();
    let bin = install(&f, archive_tool());
    let arguments = ["two words", "a \"quoted\" one", r"C:\ends in a backslash\"];
    // By bare name through `CreateProcess`, as a Rust build script starts it.
    let output = Command::new("probe")
        .env("PATH", &bin)
        .args(arguments)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(7), "{stderr}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().collect::<Vec<_>>(), arguments);
    // An exit code with its high bit set, as Windows reports a crash.
    let mut crash = Command::new(bin.join("probe.exe"));
    let crash = crash.args(["exit", "3221225477"]).status().unwrap();
    assert_eq!(crash.code(), Some(0xC000_0005_u32 as i32));
}

const SOON: Duration = Duration::from_secs(10);

/// The lines of `pipe`. The channel disconnects once every process that
/// holds the pipe's other end has ended.
fn lines(pipe: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (line, lines) = mpsc::channel();
    let pipe = BufReader::new(pipe).lines().map_while(Result::ok);
    std::thread::spawn(move || pipe.for_each(|text| drop(line.send(text))));
    lines
}

#[test]
fn ending_the_launcher_ends_the_program_it_started() {
    let f = fixture();
    let bin = install(&f, archive_tool());
    let mut launcher = Command::new(bin.join("probe.exe"))
        .arg("wait")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // The program runs until this closes, and `Child::wait` would close it.
    let stdin = launcher.stdin.take();
    let stdout = lines(launcher.stdout.take().unwrap());
    assert_eq!(stdout.recv_timeout(SOON).as_deref(), Ok("wait"));
    launcher.kill().unwrap();
    launcher.wait().unwrap();
    let ended = stdout.recv_timeout(SOON);
    drop(stdin);
    assert_eq!(
        ended,
        Err(Disconnected),
        "the program outlived its launcher"
    );
}

/// A helper, this test binary started again, starts the launcher as Python's
/// `subprocess.run` does: no handles named and none inherited, so Windows
/// copies the helper's non-inheritable standard handles. Its job is like the
/// one `turbo run` gives a task: closing it ends its processes, none can leave.
#[test]
fn output_arrives_without_inherited_handles_and_a_job_ends_what_the_target_started() {
    const HELPER: &str = "TURBO_TEST_LAUNCHER";
    let streams = (std::io::stdin(), std::io::stdout(), std::io::stderr());
    let streams = [
        streams.0.as_raw_handle(),
        streams.1.as_raw_handle(),
        streams.2.as_raw_handle(),
    ];
    if let Some(launcher) = std::env::var_os(HELPER) {
        // Wait to be in the job.
        std::io::stdin().read_line(&mut String::new()).unwrap();
        let quoted = "\"".encode_utf16().chain(launcher.encode_wide());
        let mut line: Vec<u16> = quoted.chain("\" spawn\0".encode_utf16()).collect();
        unsafe {
            for stream in streams {
                SetHandleInformation(stream, HANDLE_FLAG_INHERIT, 0);
            }
            let mut startup: STARTUPINFOW = std::mem::zeroed();
            startup.cb = size_of_val(&startup) as u32;
            let (line, mut started) = (line.as_mut_ptr(), std::mem::zeroed());
            #[rustfmt::skip]
            let created = CreateProcessW(null(), line, null(), null(), 0, 0, null(), null(), &startup, &mut started);
            assert_ne!(created, 0);
            WaitForSingleObject(started.hProcess, INFINITE);
        }
        std::process::exit(1);
    }
    let f = fixture();
    let bin = install(&f, archive_tool());
    let test = "windows_tests::output_arrives_without_inherited_handles_and_a_job_ends_what_the_target_started";
    let mut helper = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(HELPER, bin.join("probe.exe"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let job = unsafe {
        let job = CreateJobObjectW(null(), null());
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let (class, size) = (JobObjectExtendedLimitInformation, size_of_val(&limits));
        SetInformationJobObject(job, class, (&raw const limits).cast(), size as u32);
        assert_ne!(AssignProcessToJobObject(job, helper.as_raw_handle()), 0);
        job
    };
    // Input stays open, so no process below ends by itself.
    let mut stdin = helper.stdin.take().unwrap();
    stdin.write_all(b"go\n").unwrap();
    let stdout = lines(helper.stdout.take().unwrap());
    // The target starts a child of its own, which prints `wait`.
    let mut arrived = std::iter::from_fn(|| stdout.recv_timeout(SOON).ok());
    assert!(arrived.any(|line| line == "wait"), "no output arrived");
    unsafe { CloseHandle(job) };
    let ended = stdout.recv_timeout(SOON);
    drop(stdin);
    helper.wait().unwrap();
    assert_eq!(ended, Err(Disconnected), "a process outlived the job");
}

#[test]
fn file_exports_are_still_hard_links_and_forwarders() {
    let f = fixture();
    let executables = [("tool", "bin/tool.exe"), ("helper", "bin/helper.cmd")];
    let files = Tool {
        executables: BTreeMap::from(executables.map(|(name, path)| (name.into(), path.into()))),
        ..tool()
    };
    let bin = install(&f, files.clone());
    let tree = f.store.sealed_tree(&files).unwrap().unwrap().join("bin");
    assert!(same_file::is_same_file(bin.join("tool.exe"), tree.join("tool.exe")).unwrap());
    let forwarder = fs::read_to_string(bin.join("helper.cmd")).unwrap();
    assert!(forwarder.contains(tree.join("helper.cmd").to_str().unwrap()));
}

#[test]
fn a_launcher_runs_only_while_its_seal_vouches_for_it_and_its_tree_file_is_private() {
    let f = fixture();
    let bin = install(&f, archive_tool());
    let selection = Selection::new(vec![archive_tool()]).unwrap();
    let (entry, seal) = (bin.join("probe.exe"), bin.with_file_name("seal.json"));
    let ours = fs::read(&entry).unwrap();
    let trailer = &ours[launcher::PROGRAM.len()..];
    // The environment as a turbo that embeds another program would build it.
    let program = [launcher::PROGRAM, b"another build"].concat();
    let sealed = fs::read_to_string(&seal).unwrap();
    let sealed = sealed.replace(&sha256_hex(launcher::PROGRAM), &sha256_hex(&program));
    fs::write(&seal, sealed).unwrap();
    fs::write(&entry, [&program, trailer].concat()).unwrap();
    f.store.check(&selection).unwrap();
    assert_eq!(Command::new(&entry).status().unwrap().code(), Some(7));
    // Another program, then the sealed program with another target.
    let other = launcher::trailer::encode(r"C:\Windows\System32\whoami.exe");
    for damaged in [ours, [program, other].concat()] {
        fs::write(&entry, damaged).unwrap();
        assert!(matches!(f.store.check(&selection), Err(Error::Damaged(_))));
        let activated = f.store.activate(&canonical_repo(&f), selection.key());
        assert!(matches!(activated, Err(Error::Damaged(_))));
    }
    install(&f, archive_tool());
    f.store.check(&selection).unwrap();
    // The file the launcher starts, which is not the `bin` entry.
    let tree = f.store.sealed_tree(&archive_tool()).unwrap().unwrap();
    icacls(&tree.join("bin").join("probe.exe"), USERS_MODIFY_FILE);
    let activated = f.store.activate(&canonical_repo(&f), selection.key());
    assert!(matches!(activated, Err(Error::Damaged(_))));
}

#[test]
fn a_store_created_under_a_shared_directory_is_private() {
    let shared = tempfile::tempdir().unwrap();
    icacls(shared.path(), USERS_MODIFY);
    let outside = tempfile::tempdir().unwrap();
    let path = shared.path().join("tools").join("store");
    let store = UserStore::at(&path, outside.path()).unwrap();
    for created in [path.parent().unwrap(), store.root()] {
        dacl::check(&dacl::open(created, true).unwrap()).unwrap();
    }
}

#[test]
fn restored_trees_inherit_the_private_store_and_rebuild_local_shims() {
    let source = fixture();
    ensure(&source, Reuse::Sealed, &Cell::new(0));
    let shared = tempfile::tempdir().unwrap();
    icacls(shared.path(), USERS_MODIFY);
    let repo = tempfile::tempdir().unwrap();
    let path = shared.path().join("store");
    // The locked plan creates the store before the cache extracts any files.
    UserStore::at(&path, repo.path()).unwrap();
    let old = source.store.sealed_tree(&tool()).unwrap().unwrap();
    let root = path.join(old.strip_prefix(source.store.root()).unwrap());
    fs::create_dir_all(root.join("bin")).unwrap();
    // Extract bytes, not the source runner's ownership or links.
    for name in ["resource", "bin/tool.exe"] {
        fs::write(root.join(name), fs::read(old.join(name)).unwrap()).unwrap();
    }
    fs::write(
        root.with_file_name("seal.json"),
        fs::read(old.with_file_name("seal.json")).unwrap(),
    )
    .unwrap();
    drop(source);

    let store = UserStore::at(&path, repo.path()).unwrap();
    let selection = Selection::new(vec![tool()]).unwrap();
    let session = store.begin_setup(repo.path(), Reuse::Verified).unwrap();
    let ensured = session
        .ensure(
            &selection,
            |_, _| panic!("restaged a restored tool"),
            |_| Ok(()),
        )
        .unwrap();
    let activation = store
        .activate(&repo.path().canonicalize().unwrap(), &ensured.env)
        .unwrap();
    store.check(&selection).unwrap();
    assert!(
        Command::new(activation.bin().join("tool.exe"))
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn an_existing_store_others_can_write_is_refused() {
    let shared = tempfile::tempdir().unwrap();
    icacls(shared.path(), USERS_MODIFY);
    let path = shared.path().join("store");
    // Inherits the shared directory's grant, as a pre-created cache would.
    fs::create_dir(&path).unwrap();
    let outside = tempfile::tempdir().unwrap();
    assert!(matches!(
        UserStore::at(&path, outside.path()),
        Err(Error::UnsafeStore(_))
    ));
    assert!(matches!(
        UserStore::existing(&path, outside.path()),
        Err(Error::UnsafeStore(_))
    ));
}

#[test]
fn activation_refuses_an_export_another_user_can_write() {
    let f = fixture();
    let ensured = ensure(&f, Reuse::Sealed, &Cell::new(0));
    let activation = f.store.activate(&canonical_repo(&f), &ensured.env).unwrap();
    let output = Command::new(activation.bin().join("tool.exe"))
        .output()
        .unwrap();
    assert!(output.status.success());

    // The export is a hard link, so this grant is on the tree file too.
    icacls(&activation.bin().join("tool.exe"), USERS_MODIFY_FILE);
    assert!(matches!(
        f.store.activate(&canonical_repo(&f), &ensured.env),
        Err(Error::Damaged(_))
    ));
}

#[test]
fn activation_refuses_a_tree_another_user_can_write() {
    let f = fixture();
    let ensured = ensure(&f, Reuse::Sealed, &Cell::new(0));
    let root = f.store.sealed_tree(&tool()).unwrap().unwrap();
    // On the directory alone, so the export's own descriptor is unchanged.
    icacls(&root, USERS_MODIFY_FILE);
    assert!(matches!(
        f.store.activate(&canonical_repo(&f), &ensured.env),
        Err(Error::NotInstalled(_))
    ));
}

#[test]
fn check_and_forced_setup_treat_a_tree_file_others_can_write_as_damage() {
    let f = fixture();
    let staged = Cell::new(0);
    ensure(&f, Reuse::Sealed, &staged);
    assert_eq!(staged.get(), 1);
    let root = f.store.sealed_tree(&tool()).unwrap().unwrap();
    icacls(&root.join("resource"), USERS_MODIFY_FILE);

    let selection = Selection::new(vec![tool()]).unwrap();
    assert!(f.store.check(&selection).is_err());
    ensure(&f, Reuse::Verified, &staged);
    assert_eq!(staged.get(), 2, "forced setup reused the tree");
    f.store.check(&selection).unwrap();
}

/// The move stays inside a store that only this user can access.
#[test]
fn setup_moves_a_cargo_home_out_of_the_repository_directory() {
    let f = fixture();
    let root = fs::canonicalize(f.repo.path()).unwrap();
    let old = f.store.repo(&root).join("cargo-home");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("config.toml"), "[net]\noffline = true\n").unwrap();
    drop(f.store.begin_setup(f.repo.path(), Reuse::Sealed).unwrap());
    let moved = f.store.cargo_home(&root).join("config.toml");
    assert_eq!(
        fs::read_to_string(moved).unwrap(),
        "[net]\noffline = true\n"
    );
    assert!(!old.exists());
}
