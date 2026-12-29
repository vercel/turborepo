use std::sync::OnceLock;

#[allow(clippy::expect_used)]
pub(crate) fn init_once<V>(cell: &OnceLock<V>, f: impl FnOnce() -> V) -> &V {
    if let Some(v) = cell.get() {
        return v;
    }
    let v = f();
    let _ = cell.set(v);
    cell.get().expect("OnceLock set above")
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use rayon::prelude::*;

    use super::*;

    #[test]
    fn nested_rayon_initializers_do_not_deadlock() {
        for threads in [2, 3, 8, 16] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            for _ in 0..20 {
                let cell: Arc<OnceLock<usize>> = Arc::new(OnceLock::new());
                let runs = AtomicUsize::new(0);
                let sums: Vec<usize> = pool.install(|| {
                    (0..256)
                        .into_par_iter()
                        .map(|_| {
                            *init_once(&cell, || {
                                runs.fetch_add(1, Ordering::Relaxed);
                                (0..64usize)
                                    .into_par_iter()
                                    .map(|i| {
                                        std::thread::yield_now();
                                        i
                                    })
                                    .sum()
                            })
                        })
                        .collect()
                });
                assert!(sums.iter().all(|&s| s == (0..64).sum::<usize>()));
                assert!(runs.load(Ordering::Relaxed) >= 1);
            }
        }
    }
}
