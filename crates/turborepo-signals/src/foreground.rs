//! A guard for a foreground child that takes over `turbo`'s terminal.

use std::io;

/// Keeps `turbo` alive while it waits for a foreground child.
///
/// The child shares `turbo`'s terminal, so Ctrl-C reaches the child directly.
/// While this guard is held, Ctrl-C does not end `turbo`: it stays alive to
/// report the child's exit status. On Unix, Ctrl-C, SIGTERM, and SIGHUP are
/// also forwarded to the child as SIGTERM.
pub struct ForegroundChild {
    #[cfg(unix)]
    slot: Option<usize>,
    #[cfg(windows)]
    _console: platform::Console,
}

/// Keeps this process alive while it waits for a foreground child.
pub fn foreground_child() -> io::Result<ForegroundChild> {
    ForegroundChild::new()
}

impl ForegroundChild {
    /// Starts protecting a foreground child. Register the child with
    /// [`Self::set_child`] once it has a pid.
    pub fn new() -> io::Result<Self> {
        #[cfg(unix)]
        {
            platform::install()?;
            Ok(Self {
                slot: Some(platform::reserve()?),
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                _console: platform::Console::listen()?,
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            Ok(Self {})
        }
    }

    /// Registers the foreground child `pid`. On Unix, Ctrl-C is forwarded to
    /// this child as SIGTERM until the guard drops. A no-op on Windows, where
    /// the shared console delivers Ctrl-C to the child itself.
    pub fn set_child(&mut self, pid: u32) -> io::Result<()> {
        #[cfg(unix)]
        {
            let slot = self
                .slot
                .ok_or_else(|| io::Error::other("foreground child already set"))?;
            platform::set_child(slot, pid)?;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
            Ok(())
        }
    }
}

#[cfg(unix)]
impl Drop for ForegroundChild {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            platform::release(slot);
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::{
        io,
        sync::{
            OnceLock,
            atomic::{AtomicI32, Ordering},
        },
    };

    const CAPACITY: usize = 8;
    const RESERVED: i32 = -1;
    const EMPTY: i32 = 0;
    static CHILDREN: [AtomicI32; CAPACITY] = [const { AtomicI32::new(EMPTY) }; CAPACITY];
    static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();

    fn forward() {
        for child in &CHILDREN {
            let pid = child.load(Ordering::Acquire);
            if pid > 0 {
                // SAFETY: `kill` is async-signal-safe and `pid` is a live child
                // registered by `set_child`.
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
        }
    }

    pub(super) fn install() -> io::Result<()> {
        let installed = INSTALLED.get_or_init(|| {
            for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                // SAFETY: `forward` only loads atomics and calls `kill`, both
                // async-signal-safe.
                unsafe { signal_hook_registry::register(signal, forward) }
                    .map_err(|err| format!("failed to register signal {signal}: {err}"))?;
            }
            Ok(())
        });
        installed.clone().map_err(io::Error::other)
    }

    pub(super) fn reserve() -> io::Result<usize> {
        CHILDREN
            .iter()
            .position(|child| {
                child
                    .compare_exchange(EMPTY, RESERVED, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            })
            .ok_or_else(|| io::Error::other("too many foreground children"))
    }

    pub(super) fn set_child(slot: usize, pid: u32) -> io::Result<()> {
        let pid = i32::try_from(pid)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "child pid out of range"))?;
        if pid <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "child pid must be positive",
            ));
        }
        CHILDREN[slot]
            .compare_exchange(RESERVED, pid, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| io::Error::other("foreground child already set"))
    }

    pub(super) fn release(slot: usize) {
        CHILDREN[slot].store(EMPTY, Ordering::Release);
    }
}

#[cfg(windows)]
mod platform {
    use std::io;

    pub(super) struct Console {
        _ctrl_c: tokio::signal::windows::CtrlC,
        _ctrl_break: tokio::signal::windows::CtrlBreak,
    }

    impl Console {
        pub(super) fn listen() -> io::Result<Self> {
            Ok(Self {
                _ctrl_c: tokio::signal::windows::ctrl_c()?,
                _ctrl_break: tokio::signal::windows::ctrl_break()?,
            })
        }
    }
}
