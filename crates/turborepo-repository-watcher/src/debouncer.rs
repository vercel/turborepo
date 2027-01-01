use std::{
    fmt::Debug,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{select, sync, time::Instant};
use tracing::trace;

pub(crate) struct Debouncer {
    bump: sync::Notify,
    serial: Mutex<Option<usize>>,
    timeout: Duration,
}

const DEFAULT_DEBOUNCE_TIMEOUT: Duration = Duration::from_millis(10);

impl Default for Debouncer {
    fn default() -> Self {
        Self::new(DEFAULT_DEBOUNCE_TIMEOUT)
    }
}

impl Debug for Debouncer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let serial = {
            self.serial
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        };
        f.debug_struct("Debouncer")
            .field("is_pending", &serial.is_some())
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl Debouncer {
    pub(crate) fn new(timeout: Duration) -> Self {
        let bump = sync::Notify::new();
        let serial = Mutex::new(Some(0));
        Self {
            bump,
            serial,
            timeout,
        }
    }

    pub(crate) fn bump(&self) -> bool {
        let mut serial = self
            .serial
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match *serial {
            None => false,
            Some(previous) => {
                *serial = Some(previous + 1);
                self.bump.notify_one();
                true
            }
        }
    }

    pub(crate) async fn debounce(&self) {
        let mut serial = {
            let serial = self
                .serial
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(serial) = *serial else {
                return;
            };
            serial
        };
        let mut deadline = Instant::now() + self.timeout;
        loop {
            let timeout = tokio::time::sleep_until(deadline);
            select! {
                _ = self.bump.notified() => {
                    trace!("debouncer notified");
                    let current_serial = {
                        let current_serial = self
                            .serial
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let Some(current_serial) = *current_serial else {
                            return;
                        };
                        current_serial
                    };
                    if current_serial == serial {
                        continue;
                    } else {
                        serial = current_serial;
                        deadline = Instant::now() + self.timeout;
                    }
                }
                _ = timeout => {
                    let mut current_serial_opt = self
                        .serial
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let Some(current_serial) = *current_serial_opt else {
                        return;
                    };
                    if current_serial == serial {
                        *current_serial_opt = None;
                        return;
                    } else {
                        serial = current_serial;
                        deadline = Instant::now() + self.timeout;
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RefreshVersion(pub(crate) usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshCompletion {
    IgnoreStale,
    Publish,
    Rerun,
}

#[derive(Debug)]
pub(crate) enum PendingRefresh {
    Current {
        version: RefreshVersion,
        debouncer: Arc<Debouncer>,
    },
    RerunAfterCurrent {
        version: RefreshVersion,
    },
}

impl PendingRefresh {
    pub(crate) fn new(version: RefreshVersion, debouncer: Arc<Debouncer>) -> Self {
        Self::Current { version, debouncer }
    }

    pub(crate) fn version(&self) -> RefreshVersion {
        match self {
            Self::Current { version, .. } | Self::RerunAfterCurrent { version } => *version,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_rerun_scheduled(&self) -> bool {
        matches!(self, Self::RerunAfterCurrent { .. })
    }

    pub(crate) fn invalidate(&mut self) {
        if let Self::Current { version, debouncer } = self
            && !debouncer.bump()
        {
            *self = Self::RerunAfterCurrent { version: *version };
        }
    }

    pub(crate) fn complete(&self, completed: RefreshVersion) -> RefreshCompletion {
        if completed != self.version() {
            return RefreshCompletion::IgnoreStale;
        }
        match self {
            Self::Current { .. } => RefreshCompletion::Publish,
            Self::RerunAfterCurrent { .. } => RefreshCompletion::Rerun,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use crate::debouncer::{Debouncer, PendingRefresh, RefreshCompletion, RefreshVersion};

    #[tokio::test]
    async fn test_debouncer() {
        let debouncer = Arc::new(Debouncer::new(Duration::from_millis(10)));
        let debouncer_copy = debouncer.clone();
        let handle = tokio::task::spawn(async move {
            debouncer_copy.debounce().await;
        });
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(2)).await;
            assert!(debouncer.bump());
        }
        let start = Instant::now();
        handle.await.unwrap();
        let end = Instant::now();
        assert!(end - start > Duration::from_millis(5));
        assert!(!debouncer.bump());
    }

    #[tokio::test]
    async fn pending_refresh_transition_matrix() {
        #[derive(Clone, Copy)]
        enum Phase {
            Debouncing,
            InFlight,
            RerunScheduled,
        }

        let current = RefreshVersion(7);
        let stale = RefreshVersion(6);

        for phase in [Phase::Debouncing, Phase::InFlight, Phase::RerunScheduled] {
            let mut refresh = match phase {
                Phase::Debouncing => {
                    PendingRefresh::new(current, Arc::new(Debouncer::new(Duration::from_secs(1))))
                }
                Phase::InFlight => {
                    let debouncer = Arc::new(Debouncer::new(Duration::ZERO));
                    debouncer.debounce().await;
                    PendingRefresh::new(current, debouncer)
                }
                Phase::RerunScheduled => PendingRefresh::RerunAfterCurrent { version: current },
            };

            assert_eq!(refresh.version(), current);
            assert_eq!(refresh.complete(stale), RefreshCompletion::IgnoreStale);
            assert_eq!(
                refresh.complete(current),
                match phase {
                    Phase::Debouncing | Phase::InFlight => RefreshCompletion::Publish,
                    Phase::RerunScheduled => RefreshCompletion::Rerun,
                }
            );

            refresh.invalidate();
            assert_eq!(refresh.version(), current);
            assert_eq!(
                refresh.is_rerun_scheduled(),
                !matches!(phase, Phase::Debouncing)
            );
            assert_eq!(refresh.complete(stale), RefreshCompletion::IgnoreStale);
            assert_eq!(
                refresh.complete(current),
                match phase {
                    Phase::Debouncing => RefreshCompletion::Publish,
                    Phase::InFlight | Phase::RerunScheduled => RefreshCompletion::Rerun,
                }
            );

            refresh.invalidate();
            assert_eq!(
                refresh.is_rerun_scheduled(),
                !matches!(phase, Phase::Debouncing)
            );
        }
    }
}
