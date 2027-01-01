//! Parallel builds against an immutable preceding generation or fixed seed.
use super::{Completed, Manifest, Settings, State, file_digest, info};
use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::Instant;

impl Manifest {
    pub(super) fn build_job(
        &self,
        repo: &Path,
        index: usize,
        settings: &Settings,
    ) -> Result<Completed, String> {
        let count = self.package.len();
        let position = index % count;
        let stage = (index / count + 1) as u8;
        let entry = &self.package[position];
        info!(
            "stage{stage} [{}/{}] {} {}",
            position + 1,
            count,
            entry.name,
            entry.version
        );
        let mut s = settings.clone();
        s.version = Some(entry.version.clone());
        let start = Instant::now();
        let outputs = self
            .build_one(repo, entry, &s)
            .map_err(|e| format!("stage{stage} {}: {e}", entry.name))?;
        let files = outputs
            .iter()
            .map(|file| {
                Ok((
                    file.file_name().unwrap().to_string_lossy().into_owned(),
                    file_digest(file)?,
                ))
            })
            .collect::<Result<_, String>>()?;
        Ok(Completed {
            stage,
            package: entry.name.clone(),
            recipe: entry.key()?,
            files,
            elapsed_ms: start.elapsed().as_millis().try_into().ok(),
            guest_check: None,
        })
    }

    pub(super) fn rebuild(
        &self,
        repo: &Path,
        settings: &Settings,
        path: &Path,
        state: &mut State,
        mut jobs: Vec<usize>,
        limit: usize,
    ) -> Result<(), String> {
        let workers = limit.min(jobs.len());
        let mut s = settings.clone();
        if limit > 1 {
            // Stage 1 has no timing data. Use source size as an estimate.
            jobs.sort_by_key(|&n| {
                std::cmp::Reverse(match n.checked_sub(self.package.len()) {
                    Some(prev) => state.completed[prev].elapsed_ms,
                    None => self.package[n].size,
                })
            });
            if s.jobs.is_none() {
                let cpus = thread::available_parallelism().map_or(1, usize::from);
                s.jobs = Some((cpus / workers).max(1));
            }
        }
        schedule(
            jobs,
            workers,
            |n| self.build_job(repo, n, &s),
            |n, record| {
                state.record(n, record);
                state.save(path)
            },
        )
    }
}

impl State {
    fn record(&mut self, index: usize, record: Completed) {
        self.ready.insert(index, record);
        while let Some(job) = self.ready.remove(&self.completed.len()) {
            self.completed.push(job);
        }
    }
}

// Serialize checkpoint publication with work assignment. A failed build or
// save stops new jobs. Other workers still save their in-flight successes.
fn schedule<T>(
    jobs: Vec<usize>,
    workers: usize,
    build: impl Fn(usize) -> Result<T, String> + Sync,
    save: impl FnMut(usize, T) -> Result<(), String> + Send,
) -> Result<(), String> {
    struct Queue<S> {
        remaining: std::vec::IntoIter<usize>,
        save: S,
        result: Result<(), String>,
    }
    let queue = Mutex::new(Queue {
        remaining: jobs.into_iter(),
        save,
        result: Ok(()),
    });
    let run = || loop {
        let index = {
            let mut q = queue.lock().unwrap();
            if q.result.is_err() {
                return;
            }
            let Some(index) = q.remaining.next() else {
                return;
            };
            index
        };
        let result = build(index);
        let mut q = queue.lock().unwrap();
        if let Err(err) = result.and_then(|job| (q.save)(index, job))
            && q.result.is_ok()
        {
            q.result = Err(err);
        }
    };
    thread::scope(|scope| {
        for _ in 1..workers {
            if thread::Builder::new().spawn_scoped(scope, run).is_err() {
                break;
            }
        }
        run();
    });
    queue.into_inner().unwrap().result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn out_of_order_records_survive_a_restart_and_coalesce() {
        let m = Manifest::parse(include_str!("../../tests/fixtures/bootstrap-smoke.toml")).unwrap();
        let mut state = State::default();
        let job = |index: usize| {
            let entry = &m.package[index % 2];
            Completed {
                stage: (index / 2 + 1) as u8,
                package: entry.name.clone(),
                recipe: entry.key().unwrap(),
                files: Default::default(),
                elapsed_ms: Some(index as u64),
                guest_check: None,
            }
        };
        let mut seeded = State::default();
        seeded.record(1, job(1));
        assert!(m.check_order(&seeded).is_err());
        seeded.fixed_seed = true;
        let data = serde_json::to_vec(&seeded).unwrap();
        let mut seeded: State = serde_json::from_slice(&data).unwrap();
        m.check_order(&seeded).unwrap();
        seeded.record(0, job(0));
        assert_eq!(seeded.completed.len(), 2);
        assert!(seeded.ready.is_empty());
        state.record(0, job(0));
        state.record(1, job(1));
        state.record(3, job(3));
        m.check_order(&state).unwrap();
        let data = serde_json::to_vec(&state).unwrap();
        let mut state: State = serde_json::from_slice(&data).unwrap();
        m.check_order(&state).unwrap();
        assert_eq!(state.ready[&3].elapsed_ms, Some(3));
        state.ready.insert(4, job(4));
        assert!(m.check_order(&state).is_err());
        state.ready.remove(&4);
        state.ready.insert(3, job(2));
        assert!(m.check_order(&state).is_err());
        state.ready.insert(3, job(3));
        state.record(2, job(2));
        m.check_order(&state).unwrap();
        assert!(state.ready.is_empty());
        assert_eq!(state.completed.len(), 4);
        let json = serde_json::to_value(state).unwrap();
        assert!(json.get("ready").is_none());
        assert!(json.get("fixed_seed").is_none());
    }

    #[test]
    fn stop_scheduling_after_a_checkpoint_failure() {
        let started = AtomicUsize::new(0);
        let err = schedule(
            (0..100).collect(),
            3,
            |_| {
                started.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            |_, _| Err("save failed".into()),
        )
        .unwrap_err();
        assert_eq!(err, "save failed");
        assert!((1..=3).contains(&started.load(Ordering::SeqCst)));
    }
}
