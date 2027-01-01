//! Prefetch pinned archives independently while retaining manifest order.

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
        let workers = s.jobs.unwrap_or(1).min(tasks.len());
        if workers <= 1 && !s.offline {
            return tasks.iter().map(|task| task.run(&s)).collect();
        }
        let results = crate::parallel::map(
            &tasks,
            workers,
            |task| task.expected.size,
            |task| task.run(&s),
        );
        let mut files = Vec::new();
        let mut errors = Vec::new();
        for (task, result) in tasks.iter().zip(results) {
            match result {
                Ok(file) => files.push(file),
                Err(e) => errors.push(format!("{}: {e}", task.package)),
            }
        }
        if errors.is_empty() {
            Ok(files)
        } else {
            Err(errors.join("\n"))
        }
    }
}
