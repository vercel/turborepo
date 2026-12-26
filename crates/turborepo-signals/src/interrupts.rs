//! One owner for the process's Ctrl-C registration.

use std::io;

use crate::signals::Signal;

/// The process's Ctrl-C owner.
///
/// Callers wait for Ctrl-C and suppress console Ctrl-C through this type so
/// platform signal and console handling lives in one place.
pub struct Interrupts;

/// Keeps a console Ctrl-C or Ctrl-Break from ending this process while the
/// guard is held.
pub struct ConsoleInterruptGuard {
    #[cfg(windows)]
    _guard: Option<windows::Swallowing>,
}

impl Interrupts {
    /// Waits for one Ctrl-C from the process's terminal or console.
    pub async fn ctrl_c() -> io::Result<Signal> {
        tokio::signal::ctrl_c().await?;
        Ok(Signal::Interrupt)
    }

    /// Suppresses console Ctrl-C and Ctrl-Break events while an installer
    /// waits on a child that shares this process's console.
    pub fn swallow_console() -> ConsoleInterruptGuard {
        ConsoleInterruptGuard {
            #[cfg(windows)]
            _guard: windows::Swallowing::start(),
        }
    }
}

#[cfg(windows)]
mod windows {
    use windows_sys::Win32::{
        Foundation::{BOOL, FALSE, TRUE},
        System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler},
    };

    unsafe extern "system" fn swallow(event: u32) -> BOOL {
        BOOL::from(matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT))
    }

    static CTRL_HANDLER_USERS: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

    pub(super) struct Swallowing;

    impl Swallowing {
        pub(super) fn start() -> Option<Self> {
            let mut waiting = CTRL_HANDLER_USERS
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            // SAFETY: `swallow` is a valid handler for the life of the process.
            if *waiting == 0 && unsafe { SetConsoleCtrlHandler(Some(swallow), TRUE) } == 0 {
                return None;
            }
            *waiting += 1;
            Some(Self)
        }
    }

    impl Drop for Swallowing {
        fn drop(&mut self) {
            let mut waiting = CTRL_HANDLER_USERS
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *waiting -= 1;
            if *waiting == 0 {
                // SAFETY: removes the handler the first waiter registered.
                unsafe { SetConsoleCtrlHandler(Some(swallow), FALSE) };
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::Interrupts;

    #[test]
    fn console_guard_is_reentrant() {
        let first = Interrupts::swallow_console();
        let second = Interrupts::swallow_console();
        drop(first);
        drop(second);
    }
}
