use std::{fmt::Debug, sync::Mutex, time::Duration};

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

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use crate::debouncer::Debouncer;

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
}
