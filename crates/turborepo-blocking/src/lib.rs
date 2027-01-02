//! Guard rails for threads and blocking.
//!
//! Synchronous work stays synchronous. When synchronous, CPU-bound, or
//! borrowed work runs inside an async function, wrap it in [`block_in_place`];
//! when it is owned and `'static`, [`spawn_blocking`] runs it on tokio's
//! blocking pool instead. Both are safe outside tokio and on current-thread
//! runtimes.

/// Safe ceiling for rayon's global thread pool.
///
/// Rayon has a known initialization race condition that can deadlock
/// above ~90 threads on Linux. In [testing][issue], 96 cores always
/// deadlocked while 60 cores never did. 72 is a conservative cap — the
/// highest multiple of 8 below the observed failure threshold — giving
/// headroom against variance across kernel versions and schedulers.
///
/// [issue]: https://github.com/vercel/turborepo/issues/12251
pub const MAX_RAYON_THREADS: usize = 72;

/// Scale a CPU count to a safe rayon thread pool size.
///
/// Uses all available cores up to [`MAX_RAYON_THREADS`], then caps.
/// Always returns at least 1.
pub fn scale_thread_count(cpus: usize) -> usize {
    cpus.clamp(1, MAX_RAYON_THREADS)
}

/// Run a blocking closure, notifying the tokio runtime when possible.
///
/// On a multi-threaded tokio runtime this calls `tokio::task::block_in_place`
/// so the runtime can spawn a replacement worker. On current-thread runtimes
/// (common in tests) or outside of tokio the closure runs directly.
pub fn block_in_place<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current().map(|h| h.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
        _ => f(),
    }
}

/// Run a blocking closure on tokio's blocking thread pool when a runtime is
/// present.
///
/// On current-thread and multi-threaded tokio runtimes this calls
/// `tokio::task::spawn_blocking`, keeping the async worker free. Outside of
/// tokio the closure runs directly and its result is `Ok`.
pub async fn spawn_blocking<F, R>(f: F) -> Result<R, tokio::task::JoinError>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle.spawn_blocking(f).await,
        Err(_) => Ok(f()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_thread_count_clamps_to_safe_bounds() {
        assert_eq!(scale_thread_count(0), 1);
        for cpus in 1..=MAX_RAYON_THREADS {
            assert_eq!(scale_thread_count(cpus), cpus);
        }
        for cpus in (MAX_RAYON_THREADS + 1)..=256 {
            assert_eq!(scale_thread_count(cpus), MAX_RAYON_THREADS);
        }
        assert_eq!(scale_thread_count(usize::MAX), MAX_RAYON_THREADS);
    }

    #[test]
    fn block_in_place_works_outside_runtime() {
        let caller = std::thread::current().id();
        let value = String::from("borrowed");
        let (worker, len) = block_in_place(|| (std::thread::current().id(), value.len()));
        assert_eq!(worker, caller);
        assert_eq!(len, 8);
    }

    #[tokio::test]
    async fn block_in_place_works_on_current_thread_runtime() {
        let caller = std::thread::current().id();
        let value = String::from("borrowed");
        let (worker, len) = block_in_place(|| (std::thread::current().id(), value.len()));
        assert_eq!(worker, caller);
        assert_eq!(len, 8);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn block_in_place_works_on_multi_thread_runtime() {
        // Running on the sole worker thread proves tokio::task::block_in_place
        // exits the async context and yields the worker so the spawned task runs.
        let result = tokio::spawn(async {
            block_in_place(|| {
                tokio::runtime::Handle::current()
                    .block_on(async { tokio::spawn(async { 42 }).await.unwrap() })
            })
        })
        .await
        .unwrap();
        assert_eq!(result, 42);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_in_place_with_rayon_completes() {
        let result = block_in_place(|| {
            use rayon::prelude::*;
            (0..1000).into_par_iter().map(|i| i * 2).sum::<i64>()
        });
        assert_eq!(result, 999_000);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_in_place_works_inside_blocking_task() {
        let result = tokio::task::spawn_blocking(|| block_in_place(|| 42)).await;
        assert_eq!(result.ok(), Some(42));
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut future = std::pin::pin!(future);
        loop {
            if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
                return output;
            }
        }
    }

    #[test]
    fn spawn_blocking_works_outside_runtime() {
        let current = std::thread::current().id();
        let worker = block_on(spawn_blocking(|| std::thread::current().id()));
        assert_eq!(worker.ok(), Some(current));
    }

    #[tokio::test]
    async fn spawn_blocking_works_on_current_thread_runtime() {
        let current = std::thread::current().id();
        let worker = spawn_blocking(|| std::thread::current().id()).await.ok();
        assert!(worker.is_some());
        assert_ne!(worker, Some(current));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_blocking_works_on_multi_thread_runtime() {
        let current = std::thread::current().id();
        let (worker, nested) = spawn_blocking(|| {
            let nested = tokio::runtime::Handle::current().block_on(async { 42 });
            (std::thread::current().id(), nested)
        })
        .await
        .unwrap();
        assert_ne!(worker, current);
        assert_eq!(nested, 42);
    }

    #[tokio::test]
    async fn spawn_blocking_propagates_panics_as_join_error() {
        let err = spawn_blocking(|| -> () { panic!("expected blocking panic") })
            .await
            .expect_err("panicking blocking closure should return JoinError");
        assert!(err.is_panic());
    }
}
