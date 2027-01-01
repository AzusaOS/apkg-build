//! Prefetch pinned archives independently while retaining manifest order.
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Manifest, Settings, split_source};
use crate::recipe::{FileInfo, Package};
use crate::{Distfile, info, sources};

struct Download {
    package: String,
    url: String,
    name: String,
    expected: FileInfo,
}

impl Download {
    fn run(&self, settings: &Settings) -> Result<Distfile, String> {
        info!("Checking {}", self.name);
        let pkg = Package {
            full_name: self.package.clone(),
            dir: Default::default(),
        };
        let file = sources::Cache {
            pkg: &pkg,
            settings,
            mode: sources::Mode::Normal,
        }
        .obtain(&self.url, &self.name, Some(&self.expected))?;
        Ok(Distfile {
            name: self.name.clone(),
            path: file.path,
            info: file.info,
        })
    }
}

impl Manifest {
    /// Warm the source cache or verify the supplied offline distfiles.
    pub fn fetch(&self, settings: &Settings) -> Result<(), String> {
        self.fetch_sources(settings).map(drop)
    }

    /// Fetch or verify every pinned source and return them in manifest order.
    /// The result can be passed to [`crate::export_distfiles`].
    /// [`Settings::jobs`] selects concurrent transfers (default 1, at most 16).
    ///
    /// # Errors
    /// An invalid manifest, unavailable source or digest mismatch.
    pub fn fetch_sources(&self, settings: &Settings) -> Result<Vec<Distfile>, String> {
        self.validate(settings, 1)?;
        let mut s = settings.clone();
        s.stage = Some((1, self.epoch));
        s.strict = true;
        let mut tasks = Vec::new();
        for p in &self.package {
            let mut metadata = p.metadata()?;
            for source in p.sources() {
                let (url, name) = split_source(source);
                // metadata() validated these exact filenames and rejected duplicates.
                let expected = metadata.files.remove(&name).unwrap();
                tasks.push(Download {
                    package: p.name.clone(),
                    url,
                    name,
                    expected,
                });
            }
        }
        let workers = s.jobs.unwrap_or(1).clamp(1, 16).min(tasks.len());
        if workers <= 1 && !s.offline {
            return tasks.iter().map(|task| task.run(&s)).collect();
        }
        let mut order: Vec<usize> = (0..tasks.len()).collect();
        if workers > 1 {
            // Overlap the largest downloads with the smaller ones.
            order.sort_by_key(|&i| std::cmp::Reverse(tasks[i].expected.size));
        }
        let next = AtomicUsize::new(0);
        let worker = || {
            let mut done = Vec::new();
            while let Some(&i) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                done.push((i, tasks[i].run(&s)));
            }
            done
        };
        let mut results = std::thread::scope(|scope| {
            // The caller also consumes work, including when a host cannot
            // start another thread.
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
        let mut files = Vec::new();
        let mut errors = Vec::new();
        for (i, result) in results {
            match result {
                Ok(file) => files.push(file),
                Err(e) => errors.push(format!("{}: {e}", tasks[i].package)),
            }
        }
        if errors.is_empty() {
            Ok(files)
        } else {
            Err(errors.join("\n"))
        }
    }
}
