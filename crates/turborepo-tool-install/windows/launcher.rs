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
    window_and_flags: [u32; 8],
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
const CTRL_BREAK_EVENT: u32 = 1;
const INFINITE: u32 = u32::MAX;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCommandLineW() -> *mut u16;
    fn GetStartupInfoW(startup: *mut StartupInfo);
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
    fn TerminateProcess(process: Handle, code: u32) -> i32;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
}

fn fail(reason: impl Display) -> ! {
    eprintln!("turbo launcher: {reason}");
    process::exit(CANNOT_RUN)
}

/// [`fail`] with the last error of a Windows function.
fn fail_os(action: impl Display) -> ! {
    fail(format_args!("{action}: {}", io::Error::last_os_error()))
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
        // `turbo run` stops a task by ending the process it started, which is
        // this launcher. Closing the job's only handle then ends the target.
        // Processes the target starts stay out of the job, so they outlive
        // the launcher exactly as they would outlive the target alone.
        let job = CreateJobObjectW(ptr::null(), ptr::null());
        let limits = JobLimits {
            flags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
            ..mem::zeroed()
        };
        let (info, size) = (ptr::from_ref(&limits).cast(), size_of::<JobLimits>() as u32);
        if job.is_null() || SetInformationJobObject(job, JOB_LIMITS, info, size) == 0 {
            fail_os("cannot create a job");
        }
        // A handler function, never the null handler: a new process inherits
        // the null handler and would ignore Ctrl+C itself.
        SetConsoleCtrlHandler(leave_to_target, 1);

        let mut startup: StartupInfo = mem::zeroed();
        GetStartupInfoW(&mut startup);
        let mut started: ProcessInfo = mem::zeroed();
        // The original command line, unparsed: the target splits it by its
        // own rules, which re-quoted arguments might not survive.
        let (application, null) = (application.as_ptr(), ptr::null());
        let created = CreateProcessW(
            application,
            GetCommandLineW(),
            null,
            null,
            1,
            0,
            null,
            ptr::null(),
            &startup,
            &mut started,
        );
        if created == 0 {
            fail_os(format_args!("cannot start {target}"));
        }
        if AssignProcessToJobObject(job, started.process) == 0 {
            let error = io::Error::last_os_error();
            TerminateProcess(started.process, CANNOT_RUN as u32);
            fail(format_args!("cannot add {target} to its job: {error}"));
        }
        WaitForSingleObject(started.process, INFINITE);
        let mut code = CANNOT_RUN as u32;
        GetExitCodeProcess(started.process, &mut code);
        process::exit(code as i32)
    }
}
