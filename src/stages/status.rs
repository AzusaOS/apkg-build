//! Read a live checkpoint, or verify a completed stage without a VM.
use super::{Completed, Entry, Manifest, State, digest, file_digest};
use crate::{Settings, info};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

impl State {
    pub(super) fn job(&self, index: usize) -> Option<&Completed> {
        self.completed.get(index).or_else(|| self.ready.get(&index))
    }

    /// Validate recorded filenames before consulting the filesystem. Reuse
    /// exactly the same verification for complete stages and partial resumes.
    pub(super) fn verify_archives(
        &self,
        packages: &[Entry],
        stage: u8,
        dir: &Path,
        platform: &str,
        jobs: usize,
    ) -> Result<Vec<PathBuf>, String> {
        let start = usize::from(stage - 1) * packages.len();
        let mut files = Vec::new();
        for (i, entry) in packages.iter().enumerate() {
            if let Some(done) = self.job(start + i) {
                files.extend(done.files_to_verify(entry, dir, platform)?);
            }
        }
        if !files.is_empty() {
            info!(
                "stage{stage}: verifying {} checkpoint archives",
                files.len()
            );
        }
        crate::parallel::try_map(
            &files,
            jobs,
            |(path, _)| path.metadata().map_or(0, |meta| meta.len()),
            |(path, expected)| {
                if file_digest(path)? != *expected {
                    return Err(format!("{}: checkpoint digest mismatch", path.display()));
                }
                Ok(path.clone())
            },
        )
    }
}

/// Job progress and results recorded in a trusted checkpoint.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct Status {
    pub completed_jobs: usize,
    pub total_jobs: usize,
    pub archives: usize,
    pub image_digest: Option<String>,
    pub next: Option<PendingJob>,
    /// Stages that passed this manifest's guest script. Absent if it has no script.
    pub guest_checks_passed: Option<Vec<u8>>,
    /// Completed package jobs in manifest order, including later successes
    /// when an earlier job is unfinished.
    pub jobs: Vec<JobStatus>,
}

/// Time spent on a successful package build, excluding seed setup and stage checks.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct JobStatus {
    pub stage: u8,
    pub package: String,
    /// Wall-clock time including source acquisition, packaging and output hashing.
    /// Older checkpoints have no timing data.
    pub elapsed_ms: Option<u64>,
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
        let prefix = state.completed.len();
        let completed_jobs = prefix + state.ready.len();
        let total_jobs = self.package.len() * 3;
        let guest_checks_passed = (!self.verify.trim().is_empty()).then(|| {
            let key = digest(&self.verify);
            state
                .completed
                .chunks_exact(self.package.len())
                .filter_map(|jobs| jobs.last())
                .filter(|job| job.guest_check.as_ref() == Some(&key))
                .map(|job| job.stage)
                .collect()
        });
        let jobs = state
            .completed
            .iter()
            .chain(state.ready.values())
            .map(|job| JobStatus {
                stage: job.stage,
                package: job.package.clone(),
                elapsed_ms: job.elapsed_ms,
            })
            .collect();
        let next = (completed_jobs < total_jobs).then(|| {
            let p = &self.package[prefix % self.package.len()];
            PendingJob {
                stage: (prefix / self.package.len() + 1) as u8,
                package: p.name.clone(),
                version: p.version.clone(),
            }
        });
        Ok(Status {
            completed_jobs,
            total_jobs,
            next,
            guest_checks_passed,
            jobs,
            archives: state
                .completed
                .iter()
                .chain(state.ready.values())
                .map(|p| p.files.len())
                .sum(),
            image_digest: state.image_digest,
        })
    }

    /// Verify the seed identity, completed jobs and every archive through the
    /// requested stage without writing files or running a guest. [`Settings::jobs`]
    /// selects concurrent hashes for seeds and archives (default 1, maximum 16).
    ///
    /// # Errors
    /// The workspace is locked, incomplete or inconsistent.
    pub fn verify(&self, settings: &Settings, through: u8) -> Result<(), String> {
        self.verify_workspace(settings, through, false).map(drop)
    }

    /// Check the seed identity and hashes of all recorded archives through
    /// the given stage, even if the run stopped partway through a stage.
    /// Includes successful jobs beyond a gap in the checkpoint. Returns the
    /// number of verified archives. Unrecorded files are ignored only in
    /// incomplete stages. Use [`Self::verify`] to require a complete run.
    ///
    /// # Errors
    /// The workspace is locked or the checkpoint or an archive is inconsistent.
    pub fn verify_recorded(&self, settings: &Settings, through: u8) -> Result<usize, String> {
        self.verify_workspace(settings, through, true)
    }

    fn verify_workspace(
        &self,
        settings: &Settings,
        through: u8,
        partial: bool,
    ) -> Result<usize, String> {
        let target = self.validate(settings, through)?;
        let root = &settings.out_dir;
        let lock = fs::File::open(root).map_err(|e| format!("{}: {e}", root.display()))?;
        lock.try_lock_shared()
            .map_err(|e| format!("cannot lock bootstrap {}: {e}", root.display()))?;
        let (identity, _) = self.identity(settings, &target)?;
        let state = self.open_state(root, &root.join("bootstrap.json"), identity, true)?;
        let required = usize::from(through) * self.package.len();
        if !partial && state.completed.len() < required {
            return Err(format!(
                "stage{through} incomplete: {} of {required} required package jobs recorded",
                state.completed.len() + state.ready.len()
            ));
        }
        let mut total = 0;
        for stage in 1..=through {
            let dir = root.join(format!("stage{stage}"));
            let produced = state.verify_archives(
                &self.package,
                stage,
                &dir,
                &target.platform,
                settings.jobs.unwrap_or(1),
            )?;
            total += produced.len();
            if state.completed.len() < usize::from(stage) * self.package.len() {
                info!(
                    "stage{stage} incomplete: verified {} recorded archives",
                    produced.len()
                );
                break;
            }
            Self::check_files(stage, &dir, &produced)?;
            info!("stage{stage}: verified {} archives", produced.len());
        }
        Ok(total)
    }
}
