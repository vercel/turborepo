use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use tokio::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimeoutWaitDecision {
    ContinueUntil(Instant),
    Expired,
}

/// A timeout that can be bumped forward in time by calling reset.
///
/// Calling reset with a new duration will change the deadline
/// to the current time plus the new duration. It is non-mutating
/// and can be called from multiple threads.
#[derive(Debug)]
pub(crate) struct BumpTimeout {
    start: Instant,
    increment: Duration,
    deadline: AtomicU64,
}

impl BumpTimeout {
    #[allow(dead_code)]
    pub(crate) fn new(increment: Duration) -> Self {
        let start = Instant::now();
        let millis = Self::next_deadline_ms(Duration::ZERO, increment);
        Self {
            start,
            deadline: AtomicU64::new(millis),
            increment,
        }
    }

    fn next_deadline_ms(elapsed: Duration, increment: Duration) -> u64 {
        elapsed
            .saturating_add(increment)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64
    }

    fn wait_decision(waited_until: Instant, current_deadline: Instant) -> TimeoutWaitDecision {
        if current_deadline > waited_until {
            TimeoutWaitDecision::ContinueUntil(current_deadline)
        } else {
            TimeoutWaitDecision::Expired
        }
    }

    pub(crate) fn duration(&self) -> Duration {
        Duration::from_millis(self.deadline.load(Ordering::Relaxed))
    }

    #[allow(dead_code)]
    pub(crate) fn deadline(&self) -> Instant {
        self.start + self.duration()
    }

    #[allow(dead_code)]
    pub(crate) fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    /// Resets the deadline to the current time plus the given duration.
    pub(crate) fn reset(&self) {
        let next = Self::next_deadline_ms(self.start.elapsed(), self.increment);
        self.deadline.store(next, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    pub(crate) fn as_instant(&self) -> Instant {
        self.start + self.duration()
    }

    /// Waits until the deadline is reached, but if the deadline is
    /// changed while waiting, it will wait until the new deadline is reached.
    #[allow(dead_code)]
    pub(crate) async fn wait(&self) {
        let mut deadline = self.as_instant();
        loop {
            tokio::time::sleep_until(deadline).await;
            match Self::wait_decision(deadline, self.as_instant()) {
                TimeoutWaitDecision::ContinueUntil(new_deadline) => deadline = new_deadline,
                TimeoutWaitDecision::Expired => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use proptest::prelude::*;
    use tokio::time::Instant;

    use super::{BumpTimeout, TimeoutWaitDecision};

    #[test]
    fn timeout_wait_decision_table() {
        let base = Instant::now();
        let t10 = base + Duration::from_millis(10);
        let t20 = base + Duration::from_millis(20);

        assert_eq!(
            BumpTimeout::wait_decision(t10, base),
            TimeoutWaitDecision::Expired
        );
        assert_eq!(
            BumpTimeout::wait_decision(t10, t10),
            TimeoutWaitDecision::Expired
        );
        assert_eq!(
            BumpTimeout::wait_decision(t10, t20),
            TimeoutWaitDecision::ContinueUntil(t20)
        );
        assert_eq!(
            BumpTimeout::next_deadline_ms(Duration::from_millis(25), Duration::from_millis(100)),
            125
        );
        assert_eq!(
            BumpTimeout::next_deadline_ms(Duration::MAX, Duration::from_secs(1)),
            u64::MAX
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn deadline_progression_extends_on_resets_and_expires_after_idle_gap(
            increment_ms in 1u64..5_000,
            gaps_ms in proptest::collection::vec(0u64..6_000, 0..30),
        ) {
            let base = Instant::now();
            let increment = Duration::from_millis(increment_ms);
            let mut waited_until = base + Duration::from_millis(
                BumpTimeout::next_deadline_ms(Duration::ZERO, increment),
            );
            let mut current_deadline = waited_until;
            let mut now_ms = 0u64;
            let mut last_reset_ms = 0u64;

            for gap in gaps_ms {
                let next_event_ms = now_ms.saturating_add(gap);
                let deadline_ms = last_reset_ms.saturating_add(increment_ms);

                if next_event_ms < deadline_ms {
                    now_ms = next_event_ms;
                    last_reset_ms = now_ms;
                    let next_ms = BumpTimeout::next_deadline_ms(
                        Duration::from_millis(now_ms),
                        increment,
                    );
                    current_deadline = base + Duration::from_millis(next_ms);
                    prop_assert_eq!(next_ms, last_reset_ms.saturating_add(increment_ms));
                    if gap > 0 || current_deadline > waited_until {
                        prop_assert_eq!(
                            BumpTimeout::wait_decision(waited_until, current_deadline),
                            TimeoutWaitDecision::ContinueUntil(current_deadline)
                        );
                    }
                } else {
                    loop {
                        match BumpTimeout::wait_decision(waited_until, current_deadline) {
                            TimeoutWaitDecision::ContinueUntil(next) => {
                                prop_assert!(next > waited_until);
                                waited_until = next;
                            }
                            TimeoutWaitDecision::Expired => {
                                prop_assert_eq!(
                                    waited_until,
                                    base + Duration::from_millis(deadline_ms)
                                );
                                break;
                            }
                        }
                    }
                    return Ok(());
                }
            }

            let final_deadline = base + Duration::from_millis(last_reset_ms.saturating_add(increment_ms));
            loop {
                match BumpTimeout::wait_decision(waited_until, current_deadline) {
                    TimeoutWaitDecision::ContinueUntil(next) => waited_until = next,
                    TimeoutWaitDecision::Expired => {
                        prop_assert_eq!(waited_until, final_deadline);
                        break;
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn bump_timeout_wait_completes_after_deadline() {
        let timeout = BumpTimeout::new(Duration::from_millis(10));
        timeout.wait().await;
        assert!(
            timeout.elapsed() >= Duration::from_millis(10),
            "wait must not return before increment"
        );
    }
}
