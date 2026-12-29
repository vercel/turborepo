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
    let value = |key: &str| -> Option<u64> {
        contents.lines().find_map(|line| {
            let rest = line.strip_prefix(key)?;
            let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            Some(kb.saturating_mul(1024))
        })
    };

    if let Some(available) = value("MemAvailable:").or_else(|| value("MemAvailable ")) {
        return Some(available);
    }

    // Linux < 3.14 does not report MemAvailable. Estimate it the same way
    // sysinfo did before this query replaced it.
    let free = value("MemFree:").unwrap_or(0);
    let buffers = value("Buffers:").unwrap_or(0);
    let cached = value("Cached:").unwrap_or(0);
    let slab_reclaimable = value("SReclaimable:").unwrap_or(0);
    let shmem = value("Shmem:").unwrap_or(0);
    Some(
        free.saturating_add(buffers)
            .saturating_add(cached)
            .saturating_add(slab_reclaimable)
            .saturating_sub(shmem),
    )
}

#[cfg(target_os = "linux")]
fn os_release_value(contents: &str, key: &str) -> Option<String> {
    contents.lines().find_map(|line| {
        let value = line.strip_prefix(key)?;
        let value = value
            .trim_matches('"')
            .replace("\\\"", "\"")
            .replace("\\\\", "\\");
        (!value.is_empty()).then_some(value)
    })
}

#[cfg(target_os = "linux")]
fn linux_long_os_version() -> Option<String> {
    for path in ["/etc/os-release", "/usr/lib/os-release"] {
        let Ok(contents) = std::fs::read_to_string(path) else {
            continue;
        };
        if let Some(pretty) = os_release_value(&contents, "PRETTY_NAME=") {
            return Some(pretty);
        }
        if let Some(name) = os_release_value(&contents, "NAME=") {
            return Some(match os_release_value(&contents, "VERSION_ID=") {
                Some(version) => format!("{name} {version}"),
                None => name,
            });
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn macos_page_size() -> Option<u64> {
    macos_sysctl_u64(b"hw.pagesize\0")
        .filter(|size| *size > 0)
        .or_else(|| {
            let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            (size > 0).then_some(size as u64)
        })
}

#[cfg(target_os = "macos")]
fn macos_available_memory() -> Option<u64> {
    let page_size = macos_page_size()?;

    // `vm.page_inactive_count` is not a macOS sysctl; ask Mach for the same
    // page counts `vm_stat` reports. Speculative pages are already included in
    // `free_count`.
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    #[allow(deprecated)]
    let host = unsafe { libc::mach_host_self() };
    let result = unsafe {
        libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&mut stats as *mut libc::vm_statistics64).cast(),
            &mut count,
        )
    };
    if result == libc::KERN_SUCCESS {
        let pages = u64::from(stats.free_count).saturating_add(u64::from(stats.inactive_count));
        let available = pages.saturating_mul(page_size);
        if available > 0 {
            return Some(available);
        }
    }

    // Fall back to the page counters exposed through sysctl.
    let free = macos_sysctl_u64(b"vm.page_free_count\0")?;
    let speculative = macos_sysctl_u64(b"vm.page_speculative_count\0").unwrap_or(0);
    Some(free.saturating_add(speculative).saturating_mul(page_size))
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
    let mut buffer = [0u8; std::mem::size_of::<u64>()];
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

    // Some integer sysctls, including legacy hw.pagesize on Intel, are 4 bytes.
    match len {
        4 => {
            let bytes: [u8; 4] = buffer[..4].try_into().ok()?;
            Some(u64::from(u32::from_ne_bytes(bytes)))
        }
        8 => Some(u64::from_ne_bytes(buffer)),
        _ => None,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_available_memory() {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        assert!(available_memory() > 0);
    }

    #[test]
    fn reports_long_os_version() {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        assert!(long_os_version().is_some_and(|value| !value.is_empty()));
    }
}
