//! Small direct OS queries used by `turbo info` and crash reports.

pub(crate) fn available_memory() -> u64 {
    #[cfg(target_os = "linux")]
    {
        linux_available_memory().unwrap_or(0)
    }
    #[cfg(target_os = "macos")]
    {
        macos_available_memory().unwrap_or(0)
    }
    #[cfg(windows)]
    {
        windows_available_memory()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        0
    }
}

pub(crate) fn long_os_version() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        linux_long_os_version()
    }
    #[cfg(target_os = "macos")]
    {
        macos_long_os_version()
    }
    #[cfg(windows)]
    {
        windows_version().map(|(major, minor, build)| format!("Windows {major}.{minor}.{build}"))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
fn linux_available_memory() -> Option<u64> {
    let contents = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = contents.lines().find_map(|line| {
        line.strip_prefix("MemAvailable:")
            .or_else(|| line.strip_prefix("MemAvailable "))
    })?;
    let kb = line.split_whitespace().next()?.parse::<u64>().ok()?;
    Some(kb.saturating_mul(1024))
}

#[cfg(target_os = "linux")]
fn linux_long_os_version() -> Option<String> {
    for path in ["/etc/os-release", "/usr/lib/os-release"] {
        let Ok(contents) = std::fs::read_to_string(path) else {
            continue;
        };
        let pretty = contents.lines().find_map(|line| {
            let value = line.strip_prefix("PRETTY_NAME=")?;
            Some(
                value
                    .trim_matches('"')
                    .replace("\\\"", "\"")
                    .replace("\\\\", "\\"),
            )
        });
        if let Some(pretty) = pretty.filter(|value| !value.is_empty()) {
            return Some(pretty);
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn macos_available_memory() -> Option<u64> {
    let page_size = macos_sysctl_u64(b"hw.pagesize\0")?;
    let free = macos_sysctl_u64(b"vm.page_free_count\0")?;
    let inactive = macos_sysctl_u64(b"vm.page_inactive_count\0")?;
    Some(free.saturating_add(inactive).saturating_mul(page_size))
}

#[cfg(target_os = "macos")]
fn macos_long_os_version() -> Option<String> {
    let version = macos_sysctl_string(b"kern.osproductversion\0")?;
    Some(format!("macOS {version}"))
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn sysctlbyname(
        name: *const std::ffi::c_char,
        oldp: *mut std::ffi::c_void,
        oldlenp: *mut usize,
        newp: *mut std::ffi::c_void,
        newlen: usize,
    ) -> std::ffi::c_int;
}

#[cfg(target_os = "macos")]
fn macos_sysctl_u64(name: &[u8]) -> Option<u64> {
    let mut value = 0u64;
    let mut len = std::mem::size_of::<u64>();
    let result = unsafe {
        sysctlbyname(
            name.as_ptr().cast(),
            (&mut value as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0 && len == std::mem::size_of::<u64>()).then_some(value)
}

#[cfg(target_os = "macos")]
fn macos_sysctl_string(name: &[u8]) -> Option<String> {
    let mut buffer = [0u8; 256];
    let mut len = buffer.len();
    let result = unsafe {
        sysctlbyname(
            name.as_ptr().cast(),
            buffer.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return None;
    }
    let end = buffer[..len.min(buffer.len())]
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(len);
    String::from_utf8(buffer[..end].to_vec()).ok()
}

#[cfg(windows)]
fn windows_available_memory() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        0
    } else {
        status.ullAvailPhys
    }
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
fn windows_version() -> Option<(u32, u32, u32)> {
    let mut info = unsafe { std::mem::zeroed::<OsVersionInfoW>() };
    info.size = std::mem::size_of::<OsVersionInfoW>() as u32;
    let status = unsafe { RtlGetVersion(&mut info) };
    (status >= 0).then_some((info.major, info.minor, info.build))
}
