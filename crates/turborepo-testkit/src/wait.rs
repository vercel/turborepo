use std::{
    thread,
    time::{Duration, Instant},
};

/// Polls `check` until it returns `Some`, then returns that value, or returns
/// `None` once `timeout` elapses. `interval` bounds the time between checks,
/// shortened so the final sleep never passes the deadline.
pub fn wait_until<T>(
    timeout: Duration,
    interval: Duration,
    mut check: impl FnMut() -> Option<T>,
) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check() {
            return Some(value);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        thread::sleep(interval.min(deadline.saturating_duration_since(now)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_the_first_some_value() {
        let mut checks = 0;
        let value = wait_until(Duration::from_secs(1), Duration::from_millis(1), || {
            checks += 1;
            (checks == 3).then_some(checks)
        });
        assert_eq!(value, Some(3));
    }

    #[test]
    fn returns_none_after_the_deadline() {
        let start = Instant::now();
        let value = wait_until(Duration::from_millis(20), Duration::from_millis(5), || {
            None::<()>
        });
        assert_eq!(value, None);
        assert!(start.elapsed() >= Duration::from_millis(20));
    }
}
