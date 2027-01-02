//! OS and architecture values shared by Turborepo crates.
//!
//! [`Platform::current`] describes the compiled binary's target. Explicit
//! values describe other targets without cross-compiling. [`host_libc`]
//! classifies the running Linux host's C library, which can differ from the
//! binary's own target. Vendor naming and artifact support belong to consumers.

mod libc;

pub use libc::{Libc, LibcError, host_libc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatingSystem {
    Windows,
    Macos,
    Linux,
    /// A target outside the operating systems currently used by Turborepo.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Architecture {
    X64,
    Arm64,
    /// A target outside the architectures currently used by Turborepo.
    Unknown,
}

/// OS and architecture, independent of any vendor's artifact support.
///
/// ```
/// use turborepo_platform::{Architecture, OperatingSystem, Platform};
///
/// const TARGET: Platform = Platform::new(OperatingSystem::Linux, Architecture::Arm64);
/// assert_eq!(TARGET.arch(), Architecture::Arm64);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Platform {
    os: OperatingSystem,
    arch: Architecture,
}

impl Platform {
    pub const fn new(os: OperatingSystem, arch: Architecture) -> Self {
        Self { os, arch }
    }

    /// The compiled binary's OS and architecture, not runtime compatibility
    /// detection or a guarantee that a vendor publishes a matching artifact.
    pub const fn current() -> Self {
        Self::from_rust_target(std::env::consts::OS, std::env::consts::ARCH)
    }

    const fn from_rust_target(os: &str, arch: &str) -> Self {
        let os = match os.as_bytes() {
            b"windows" => OperatingSystem::Windows,
            b"macos" => OperatingSystem::Macos,
            b"linux" => OperatingSystem::Linux,
            _ => OperatingSystem::Unknown,
        };
        let arch = match arch.as_bytes() {
            b"x86_64" => Architecture::X64,
            b"aarch64" => Architecture::Arm64,
            _ => Architecture::Unknown,
        };
        Self::new(os, arch)
    }

    pub const fn os(self) -> OperatingSystem {
        self.os
    }

    pub const fn arch(self) -> Architecture {
        self.arch
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_rust_targets_and_unknown_fallbacks() {
        let supported = [
            (
                "windows",
                "x86_64",
                OperatingSystem::Windows,
                Architecture::X64,
            ),
            (
                "windows",
                "aarch64",
                OperatingSystem::Windows,
                Architecture::Arm64,
            ),
            ("macos", "x86_64", OperatingSystem::Macos, Architecture::X64),
            (
                "macos",
                "aarch64",
                OperatingSystem::Macos,
                Architecture::Arm64,
            ),
            ("linux", "x86_64", OperatingSystem::Linux, Architecture::X64),
            (
                "linux",
                "aarch64",
                OperatingSystem::Linux,
                Architecture::Arm64,
            ),
        ];
        for (rust_os, rust_arch, expected_os, expected_arch) in supported {
            let platform = Platform::from_rust_target(rust_os, rust_arch);
            assert_eq!(platform, Platform::new(expected_os, expected_arch));
            assert_eq!(platform.os(), expected_os);
            assert_eq!(platform.arch(), expected_arch);
        }

        let fallbacks = [
            (
                "darwin",
                "x86_64",
                OperatingSystem::Unknown,
                Architecture::X64,
            ),
            (
                "win32",
                "x86_64",
                OperatingSystem::Unknown,
                Architecture::X64,
            ),
            (
                "android",
                "aarch64",
                OperatingSystem::Unknown,
                Architecture::Arm64,
            ),
            (
                "freebsd",
                "x86_64",
                OperatingSystem::Unknown,
                Architecture::X64,
            ),
            (
                "linux",
                "x64",
                OperatingSystem::Linux,
                Architecture::Unknown,
            ),
            (
                "linux",
                "arm64",
                OperatingSystem::Linux,
                Architecture::Unknown,
            ),
            (
                "macos",
                "amd64",
                OperatingSystem::Macos,
                Architecture::Unknown,
            ),
            (
                "windows",
                "x86",
                OperatingSystem::Windows,
                Architecture::Unknown,
            ),
            (
                "linux",
                "riscv64",
                OperatingSystem::Linux,
                Architecture::Unknown,
            ),
            (
                "solaris",
                "sparc64",
                OperatingSystem::Unknown,
                Architecture::Unknown,
            ),
            ("", "", OperatingSystem::Unknown, Architecture::Unknown),
        ];
        for (rust_os, rust_arch, expected_os, expected_arch) in fallbacks {
            let platform = Platform::from_rust_target(rust_os, rust_arch);
            assert_eq!(
                platform,
                Platform::new(expected_os, expected_arch),
                "unexpected fallback for ({rust_os:?}, {rust_arch:?})"
            );
            assert_eq!(platform.os(), expected_os);
            assert_eq!(platform.arch(), expected_arch);
        }
    }

    #[test]
    fn current_platform_matches_compiled_host_target() {
        const CURRENT: Platform = Platform::current();

        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        assert_eq!(
            CURRENT,
            Platform::new(OperatingSystem::Linux, Architecture::X64)
        );
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        assert_eq!(
            CURRENT,
            Platform::new(OperatingSystem::Linux, Architecture::Arm64)
        );
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        assert_eq!(
            CURRENT,
            Platform::new(OperatingSystem::Macos, Architecture::X64)
        );
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        assert_eq!(
            CURRENT,
            Platform::new(OperatingSystem::Macos, Architecture::Arm64)
        );
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        assert_eq!(
            CURRENT,
            Platform::new(OperatingSystem::Windows, Architecture::X64)
        );
        #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
        assert_eq!(
            CURRENT,
            Platform::new(OperatingSystem::Windows, Architecture::Arm64)
        );
        #[cfg(not(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "aarch64"),
            all(target_os = "macos", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "windows", target_arch = "x86_64"),
            all(target_os = "windows", target_arch = "aarch64"),
        )))]
        assert!(
            CURRENT.os() == OperatingSystem::Unknown || CURRENT.arch() == Architecture::Unknown,
            "non-shipped host should classify at least one axis as Unknown, got {CURRENT:?}"
        );
    }
}
