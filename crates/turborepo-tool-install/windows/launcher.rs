//! The launcher an environment's `bin` holds for an `.exe` that must run
//! from its tool's tree. `src/launcher.rs` appends the trailer that names
//! the target: its absolute path as UTF-8, that path's length as a
//! little-endian `u32`, then [`MAGIC`].
//!
//! The launcher starts the target by that path, so the target finds its own
//! files, and changes nothing else: the target gets the same command line,
//! console and standard handles, and its exit code is the launcher's.

use std::{env, ffi::c_void, fmt::Display, fs, io, mem, process, ptr};

const MAGIC: &[u8] = b"turbo-launcher\0";
/// What the Unix launchers exit with when they cannot run their program.
const CANNOT_RUN: i32 = 126;

type Handle = *mut c_void;

/// `STARTUPINFOW`. The launcher passes its own to the target unread.
#[repr(C)]
struct StartupInfo {
    size: u32,
    reserved: *mut u16,
    desktop: *mut u16,
    title: *mut u16,
    window: [u32; 7],
    flags: u32,
    show_window: u16,
    reserved2_size: u16,
    reserved2: *mut u8,
    standard_handles: [Handle; 3],
}

/// `PROCESS_INFORMATION`.
#[repr(C)]
struct ProcessInfo {
    process: Handle,
    thread: Handle,
    process_id: u32,
    thread_id: u32,
}

/// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`. Only `flags` is set.
#[repr(C)]
struct JobLimits {
    time_limits: [i64; 2],
    flags: u32,
    working_set: [usize; 2],
    active_processes: u32,
    affinity: usize,
    priority_and_scheduling: [u32; 2],
    io_counters: [u64; 6],
    memory: [usize; 4],
}

const JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK: u32 = 0x1000;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
/// `JobObjectExtendedLimitInformation`.
const JOB_LIMITS: i32 = 9;
const CREATE_SUSPENDED: u32 = 0x4;
const STARTF_USESTDHANDLES: u32 = 0x100;
const STD_INPUT_HANDLE: u32 = -10i32 as u32;
const DUPLICATE_SAME_ACCESS: u32 = 2;
const CTRL_BREAK_EVENT: u32 = 1;
const INFINITE: u32 = u32::MAX;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCommandLineW() -> *mut u16;
    fn GetStartupInfoW(startup: *mut StartupInfo);
    fn GetStdHandle(id: u32) -> Handle;
    fn GetCurrentProcess() -> Handle;
    fn DuplicateHandle(
        source_process: Handle,
        source: Handle,
        target_process: Handle,
        target: *mut Handle,
        access: u32,
        inherit: i32,
        options: u32,
    ) -> i32;
    fn SetConsoleCtrlHandler(handler: unsafe extern "system" fn(u32) -> i32, add: i32) -> i32;
    fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(job: Handle, class: i32, info: *const c_void, size: u32) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    fn CreateProcessW(
        application: *const u16,
        command_line: *mut u16,
        process_attributes: *const c_void,
        thread_attributes: *const c_void,
        inherit_handles: i32,
        flags: u32,
        environment: *const c_void,
        directory: *const u16,
        startup: *const StartupInfo,
        process: *mut ProcessInfo,
    ) -> i32;
    fn ResumeThread(thread: Handle) -> u32;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
}

fn fail(reason: impl Display) -> ! {
    eprintln!("turbo launcher: {reason}");
    process::exit(CANNOT_RUN)
}

/// The target path from this file's trailer.
fn target() -> Result<String, &'static str> {
    let bytes = env::current_exe()
        .and_then(fs::read)
        .map_err(|_| "cannot read its own file")?;
    let trailer = (bytes.strip_suffix(MAGIC)).ok_or("its file names no target")?;
    let malformed = "its file names a malformed target";
    let (path, size) = trailer.split_last_chunk::<4>().ok_or(malformed)?;
    let size = u32::from_le_bytes(*size) as usize;
    let path = &path[path.len().checked_sub(size).ok_or(malformed)?..];
    match str::from_utf8(path) {
        Ok(path) if !path.is_empty() && !path.contains('\0') => Ok(path.to_owned()),
        _ => Err(malformed),
    }
}

/// Ctrl+C and Ctrl+Break reach the target too, and the target decides what
/// they mean. The launcher outlives them to return the target's exit code.
unsafe extern "system" fn leave_to_target(event: u32) -> i32 {
    (event <= CTRL_BREAK_EVENT) as i32
}

fn main() {
    let target = target().unwrap_or_else(|reason| fail(reason));
    let application: Vec<u16> = target.encode_utf16().chain([0]).collect();
    // SAFETY: every pointer names a live value of the type its function
    // documents, and all-zero structures are valid inputs to those functions.
    unsafe {
        // A handler function, never the null handler: a new process inherits
        // the null handler and would ignore Ctrl+C itself.
        SetConsoleCtrlHandler(leave_to_target, 1);

        let mut startup: StartupInfo = mem::zeroed();
        GetStartupInfoW(&mut startup);
        // The launcher's standard handles may not be inheritable: Windows
        // copies them as they are into a process whose parent named none and
        // let it inherit nothing. The target gets inheritable copies of the
        // three. A handle that cannot be copied passes as it is.
        let process = GetCurrentProcess();
        for (index, copy) in startup.standard_handles.iter_mut().enumerate() {
            let own = GetStdHandle(STD_INPUT_HANDLE - index as u32);
            if DuplicateHandle(process, own, process, copy, 0, 1, DUPLICATE_SAME_ACCESS) == 0 {
                *copy = own;
            }
        }
        startup.flags |= STARTF_USESTDHANDLES;
        let mut started: ProcessInfo = mem::zeroed();
        // The original command line, unparsed: the target splits it by its
        // own rules, which re-quoted arguments might not survive. Suspended,
        // so the target can neither exit nor start a process before its job.
        let (application, null) = (application.as_ptr(), ptr::null());
        let created = CreateProcessW(
            application,
            GetCommandLineW(),
            null,
            null,
            1,
            CREATE_SUSPENDED,
            null,
            ptr::null(),
            &startup,
            &mut started,
        );
        if created == 0 {
            let error = io::Error::last_os_error();
            fail(format_args!("cannot start {target}: {error}"));
        }
        // `turbo run` stops a task by ending the process it started, which is
        // this launcher. Closing the job's only handle then ends the target.
        // Processes the target starts stay out of the job, so they outlive
        // the launcher exactly as they would outlive the target alone. The
        // job only helps cleanup: a target that cannot join one still runs.
        let job = CreateJobObjectW(ptr::null(), ptr::null());
        let limits = JobLimits {
            flags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
            ..mem::zeroed()
        };
        let (info, size) = (ptr::from_ref(&limits).cast(), size_of::<JobLimits>() as u32);
        if !job.is_null() && SetInformationJobObject(job, JOB_LIMITS, info, size) != 0 {
            AssignProcessToJobObject(job, started.process);
        }
        ResumeThread(started.thread);
        WaitForSingleObject(started.process, INFINITE);
        let mut code = CANNOT_RUN as u32;
        GetExitCodeProcess(started.process, &mut code);
        process::exit(code as i32)
    }
}
