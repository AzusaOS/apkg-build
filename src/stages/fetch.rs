//! Prefetch pinned archives independently while retaining manifest order.

use super::{Manifest, Settings, SourcePlan};
use crate::recipe::{FileInfo, Package};
use crate::{Distfile, info, sources};
use std::collections::{BTreeMap, HashMap};

struct Download<'a> {
    package: &'a str,
    pin: &'a SourcePlan,
}

impl Download<'_> {
    fn run(&self, settings: &Settings) -> Result<Distfile, String> {
        let pin = self.pin;
        info!("Checking {}", pin.name);
        let pkg = Package {
            full_name: self.package.into(),
            dir: Default::default(),
        };
        let expected = FileInfo {
            size: pin.size,
            hashes: BTreeMap::from([("sha256".to_owned(), pin.sha256.clone())]),
            added: None,
        };
        let file = sources::Cache {
            pkg: &pkg,
            settings,
            mode: sources::Mode::Normal,
        }
        .obtain(&pin.url, &pin.name, Some(&expected))?;
        Ok(Distfile {
            name: pin.name.clone(),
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
    /// Identical pins are fetched once but appear at every declared position.
    /// The result can be passed to [`crate::export_distfiles`].
    /// [`Settings::jobs`] selects concurrent transfers (default 1, at most 16).
    ///
    /// # Errors
    /// An invalid manifest, unavailable source or digest mismatch.
    pub fn fetch_sources(&self, settings: &Settings) -> Result<Vec<Distfile>, String> {
        let preview = self.preview(settings, 1)?;
        let mut s = settings.clone();
        s.stage = Some((1, self.epoch));
        s.strict = true;
        // A pin includes the URL, local name, size and SHA-256. Stage
        // downloads use upstream only, so matching pins have no package-
        // specific mirror or metadata updates to perform.
        let mut index = HashMap::with_capacity(preview.unique_sources);
        let mut tasks = Vec::with_capacity(preview.unique_sources);
        let mut order = Vec::new();
        for p in &preview.packages {
            for pin in &p.sources {
                let i = *index.entry(pin).or_insert_with(|| {
                    tasks.push(Download {
                        package: &p.package,
                        pin,
                    });
                    tasks.len() - 1
                });
                order.push((&p.package, i));
            }
        }
        let workers = s.jobs.unwrap_or(1).min(tasks.len());
        let results = if workers <= 1 && !s.offline {
            // Keep the serial online path fail-fast.
            let mut results = Vec::with_capacity(tasks.len());
            for task in tasks {
                results.push(Ok(task.run(&s)?));
            }
            results
        } else {
            crate::parallel::map(&tasks, workers, |task| task.pin.size, |task| task.run(&s))
        };
        let mut files = Vec::with_capacity(order.len());
        let mut errors = Vec::new();
        for (package, index) in order {
            match &results[index] {
                Ok(file) => files.push(file.clone()),
                Err(e) => errors.push(format!("{package}: {e}")),
            }
        }
        if errors.is_empty() {
            Ok(files)
        } else {
            Err(errors.join("\n"))
        }
    }
}
