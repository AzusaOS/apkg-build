//! Bounded independent file operations. Reports retain the caller's order.

use std::sync::atomic::{AtomicUsize, Ordering};

/// Return the first error in input order. With one worker, stop there.
pub(crate) fn try_map<T: Sync, R: Send>(
    items: &[T],
    jobs: usize,
    size: impl Fn(&T) -> u64,
    run: impl Fn(&T) -> Result<R, String> + Sync,
) -> Result<Vec<R>, String> {
    if jobs <= 1 {
        return items.iter().map(run).collect();
    }
    map(items, jobs, size, run).into_iter().collect()
}

pub(crate) fn map<T: Sync, R: Send>(
    items: &[T],
    jobs: usize,
    size: impl Fn(&T) -> u64,
    run: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let workers = jobs.clamp(1, 16).min(items.len());
    if workers <= 1 {
        return items.iter().map(run).collect();
    }
    // Start large files first to overlap their processing with smaller files.
    let mut order: Vec<_> = (0..items.len()).collect();
    order.sort_by_cached_key(|&i| std::cmp::Reverse(size(&items[i])));
    let next = AtomicUsize::new(0);
    let worker = || {
        let mut done = Vec::new();
        while let Some(&i) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
            done.push((i, run(&items[i])));
        }
        done
    };
    let mut results = std::thread::scope(|scope| {
        // The caller also consumes work, including on hosts at the thread limit.
        let threads: Vec<_> = (1..workers)
            .map_while(|_| std::thread::Builder::new().spawn_scoped(scope, worker).ok())
            .collect();
        let mut done = worker();
        for thread in threads {
            done.extend(thread.join().unwrap());
        }
        done
    });
    results.sort_unstable_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, result)| result).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn errors_follow_input_order_across_workers() {
        for jobs in [1, 2, 16] {
            let err = super::try_map(
                &[0, 1, 2, 3],
                jobs,
                |&i| i,
                |&i| if i == 0 { Ok(i) } else { Err(i.to_string()) },
            )
            .unwrap_err();
            assert_eq!(err, "1");
        }
    }

    #[test]
    fn maintains_input_order_for_mixed_sizes_and_failures() {
        let work = [0, 45, 3, 3, 90, 4, 2, 1, 9];
        for jobs in [0, 1, 2, 4, usize::MAX] {
            let run = |&n: &u64| 100u64.checked_div(n);
            for end in 0..=work.len() {
                let inputs = &work[..end];
                assert_eq!(
                    super::map(inputs, jobs, |n| *n, run),
                    inputs.iter().map(run).collect::<Vec<_>>()
                );
            }
        }
    }
}
