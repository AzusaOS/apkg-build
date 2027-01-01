//! Read a live checkpoint, or verify a completed stage without a VM.
use super::{Manifest, State};
use crate::{Settings, info};
use serde::Serialize;
use std::fs;
use std::path::Path;

/// Recorded package jobs, independently of final guest verification.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct Status {
    pub completed_jobs: usize,
    pub total_jobs: usize,
    pub archives: usize,
    pub image_digest: Option<String>,
    pub next: Option<PendingJob>,
}

/// First job without a completed checkpoint.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct PendingJob {
    pub stage: u8,
    pub package: String,
    pub version: String,
}

impl Manifest {
    /// Read a progress snapshot without blocking the writer, touching package
    /// files, resolving the seed or starting a VM.
    ///
    /// # Errors
    /// The manifest or checkpoint is invalid or their job orders disagree.
    pub fn status(&self, root: &Path) -> Result<Status, String> {
        self.validate_entries()?;
        let state = State::read(&root.join("bootstrap.json"))?;
        self.check_order(&state)?;
        let completed_jobs = state.completed.len();
        let total_jobs = self.package.len() * 3;
        let next = (completed_jobs < total_jobs).then(|| {
            let p = &self.package[completed_jobs % self.package.len()];
            PendingJob {
                stage: (completed_jobs / self.package.len() + 1) as u8,
                package: p.name.clone(),
                version: p.version.clone(),
            }
        });
        Ok(Status {
            completed_jobs,
            total_jobs,
            next,
            archives: state.completed.iter().map(|p| p.files.len()).sum(),
            image_digest: state.image_digest,
        })
    }

    /// Verify the seed identity, completed jobs and every archive through the
    /// requested stage without writing files or running a guest.
    ///
    /// # Errors
    /// The workspace is locked, incomplete or inconsistent.
    pub fn verify(&self, settings: &Settings, through: u8) -> Result<(), String> {
        let target = self.validate(settings, through)?;
        let root = &settings.out_dir;
        let lock = fs::File::open(root).map_err(|e| format!("{}: {e}", root.display()))?;
        lock.try_lock_shared()
            .map_err(|e| format!("cannot lock bootstrap {}: {e}", root.display()))?;
        let (identity, _) = self.identity(settings, &target)?;
        let state = self.open_state(root, &root.join("bootstrap.json"), identity, true)?;
        let required = usize::from(through) * self.package.len();
        if state.completed.len() < required {
            return Err(format!(
                "stage{through} incomplete: {} of {required} required package jobs recorded",
                state.completed.len()
            ));
        }
        for stage in 1..=through {
            let dir = root.join(format!("stage{stage}"));
            let start = usize::from(stage - 1) * self.package.len();
            let mut produced = Vec::new();
            for (job, p) in state.completed[start..].iter().zip(&self.package) {
                produced.extend(job.verify(p, &dir, &target.platform)?);
            }
            Self::check_files(stage, &dir, &produced)?;
            info!("stage{stage}: verified {} archives", produced.len());
        }
        Ok(())
    }
}
