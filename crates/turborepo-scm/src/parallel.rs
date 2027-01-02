//! Flat O(1)-stack parallel worker loops built on `rayon::scope`.
//!
//! Rayon's `par_iter` splits work via recursive `join`; a worker waiting on a
//! stolen right half executes other stolen jobs on top of its own stack, so
//! stack depth grows with scheduling and nested `par_iter` loops can overflow
//! worker stacks. These helpers spawn at most `num_threads` leaf tasks and
//! suppress nested parallelism when already inside an outer worker loop.

use std::{
    cell::Cell,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

thread_local! {
    /// True while this thread is running inside an outer multi-worker flat loop.
    static IN_PARALLEL_LOOP: Cell<bool> = const { Cell::new(false) };
}

struct ParallelLoopGuard {
    prev: bool,
}

impl ParallelLoopGuard {
    fn enter() -> Self {
        let prev = IN_PARALLEL_LOOP.with(|flag| flag.replace(true));
        Self { prev }
    }
}

impl Drop for ParallelLoopGuard {
    fn drop(&mut self) {
        let _ = IN_PARALLEL_LOOP.try_with(|flag| flag.set(self.prev));
    }
}

/// Returns `true` if the current thread is already inside a multi-worker flat
/// parallel loop.
pub fn in_parallel_loop() -> bool {
    IN_PARALLEL_LOOP.with(Cell::get)
}

/// Run `work` on up to `workers` flat tasks without recursive `rayon::join`.
///
/// Spawns `workers - 1` tasks via `rayon::scope` and runs one inline on the
/// calling thread, giving each worker exclusive `&mut T` access to its own
/// output slot. When `workers <= 1` or the current thread is already inside an
/// outer parallel loop, runs `work` once on the calling thread without touching
/// Rayon.
pub fn run_flat_workers<T, F>(workers: usize, init: impl Fn() -> T, work: F) -> Vec<T>
where
    T: Send,
    F: Fn(&mut T) + Sync,
{
    if workers == 0 {
        return Vec::new();
    }
    if workers == 1 || in_parallel_loop() {
        let mut slot = init();
        work(&mut slot);
        return vec![slot];
    }

    let mut slots: Vec<T> = (0..workers).map(|_| init()).collect();
    let Some((first, rest)) = slots.split_first_mut() else {
        return slots;
    };
    let work = &work;
    rayon::scope(|s| {
        for slot in rest {
            s.spawn(move |_| {
                let _guard = ParallelLoopGuard::enter();
                work(slot);
            });
        }
        let _guard = ParallelLoopGuard::enter();
        work(first);
    });
    slots
}

/// Map `items` in parallel using a flat `AtomicUsize::fetch_add(1)` worker
/// loop, preserving input order and returning the lowest-index error on
/// failure.
///
/// Each worker initializes per-worker state via `init` once. Runs sequentially
/// on the calling thread when already inside an outer parallel loop or when at
/// most one worker would be used.
pub fn flat_par_try_map_init<T, S, U, E>(
    items: &[T],
    init: impl Fn() -> S + Sync,
    map: impl Fn(&mut S, &T) -> Result<U, E> + Sync,
) -> Result<Vec<U>, E>
where
    T: Sync,
    U: Send,
    E: Send,
{
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let workers = rayon::current_num_threads().max(1).min(items.len());
    if workers <= 1 || in_parallel_loop() {
        let mut state = init();
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            out.push(map(&mut state, item)?);
        }
        return Ok(out);
    }

    type WorkerOutput<U, E> = Result<Vec<(usize, U)>, (usize, E)>;

    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);

    let worker_outputs: Vec<WorkerOutput<U, E>> = run_flat_workers(
        workers,
        || Ok(Vec::new()),
        |slot| {
            let Ok(local) = slot else { return };
            let mut state = init();
            loop {
                if failed.load(Ordering::Relaxed) {
                    break;
                }
                let idx = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(idx) else {
                    break;
                };
                match map(&mut state, item) {
                    Ok(val) => local.push((idx, val)),
                    Err(err) => {
                        failed.store(true, Ordering::Relaxed);
                        *slot = Err((idx, err));
                        break;
                    }
                }
            }
        },
    );

    let mut ordered: Vec<Option<U>> = (0..items.len()).map(|_| None).collect();
    let mut first_err: Option<(usize, E)> = None;
    for worker_result in worker_outputs {
        match worker_result {
            Ok(entries) => {
                if first_err.is_none() {
                    for (idx, val) in entries {
                        ordered[idx] = Some(val);
                    }
                }
            }
            Err((idx, err)) => {
                if first_err.as_ref().is_none_or(|(best, _)| idx < *best) {
                    first_err = Some((idx, err));
                }
            }
        }
    }
    if let Some((_, err)) = first_err {
        return Err(err);
    }

    Ok(ordered.into_iter().flatten().collect())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn preserves_input_order() {
        let items: Vec<usize> = (0..500).collect();
        let out = flat_par_try_map_init(&items, || 10usize, |bias, &x| Ok::<_, ()>(x * 2 + *bias))
            .unwrap();
        let expected: Vec<usize> = items.into_iter().map(|x| x * 2 + 10).collect();
        assert_eq!(out, expected);
    }

    #[test]
    fn handles_empty_and_single_item() {
        let empty: Vec<usize> = Vec::new();
        assert_eq!(
            flat_par_try_map_init(&empty, || (), |_, &x| Ok::<_, ()>(x)).unwrap(),
            Vec::<usize>::new()
        );
        assert_eq!(
            flat_par_try_map_init(
                &[42usize],
                || (),
                |_, &x| {
                    // Single-item outer loop must not block nested parallelism.
                    assert!(!in_parallel_loop());
                    Ok::<_, ()>(x + 1)
                }
            )
            .unwrap(),
            vec![43]
        );
    }

    #[test]
    fn returns_lowest_index_error() {
        let items: Vec<usize> = (0..200).collect();
        let err = flat_par_try_map_init(
            &items,
            || (),
            |_, &x| {
                if x == 37 || x == 120 { Err(x) } else { Ok(x) }
            },
        )
        .unwrap_err();
        assert_eq!(err, 37);
    }

    #[test]
    fn nested_calls_stay_flat_on_small_worker_stacks() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(8)
            .stack_size(128 * 1024)
            .build()
            .unwrap();

        let outer: Vec<usize> = (0..128).collect();
        let inner: Vec<usize> = (0..128).collect();
        let sums = pool.install(|| {
            flat_par_try_map_init(
                &outer,
                || (),
                |_, &a| {
                    assert!(in_parallel_loop());
                    let row = flat_par_try_map_init(
                        &inner,
                        || (),
                        |_, &b| {
                            assert!(in_parallel_loop());
                            Ok::<_, ()>(a + b)
                        },
                    )?;
                    Ok::<_, ()>(row.into_iter().sum::<usize>())
                },
            )
            .unwrap()
        });

        for (a, sum) in sums.into_iter().enumerate() {
            let expected: usize = (0..128).map(|b| a + b).sum();
            assert_eq!(sum, expected);
        }
        assert!(!in_parallel_loop());
    }
}
