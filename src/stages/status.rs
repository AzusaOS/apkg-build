//! Read a live checkpoint, or verify a completed stage without a VM.
use super::{Completed, Entry, Manifest, State, digest, file_digest};
use crate::{Settings, info};
use serde::Serialize;
use std::collections::BTreeMap;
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
#[derive(Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Status {
    pub completed_jobs: usize,
    pub total_jobs: usize,
    pub archives: usize,
    /// True only after checking the seed and every reported archive against
    /// the checkpoint. Guest checks are always historical.
    pub archives_verified: bool,
    /// All stage 1 jobs used the same complete unsigned seed.
    pub fixed_seed: bool,
    pub image_digest: Option<String>,
    pub next: Option<PendingJob>,
    /// Stages that passed this manifest's guest script. Absent if it has no script.
    pub guest_checks_passed: Option<Vec<u8>>,
    /// Completed package jobs in manifest order, including later successes
    /// when an earlier job is unfinished.
    pub jobs: Vec<JobStatus>,
}

/// Time spent on a successful package build, excluding seed setup and stage checks.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct JobStatus {
    pub stage: u8,
    pub package: String,
    pub version: String,
    /// Digest of the serialized recipe and source pins.
    pub recipe_sha256: String,
    /// Archive filenames within this stage and their recorded SHA-256 digests.
    pub files: BTreeMap<String, String>,
    /// Wall-clock time including source acquisition, packaging and output hashing.
    /// Older checkpoints have no timing data.
    pub elapsed_ms: Option<u64>,
}

/// First job without a completed checkpoint.
#[derive(Debug, PartialEq, Eq, Serialize)]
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
        Ok(self.summarize(state, 3, false))
    }

    fn summarize(&self, state: State, through: u8, archives_verified: bool) -> Status {
        let prefix = state.completed.len();
        let total_jobs = self.package.len() * usize::from(through);
        let guest_checks_passed = (!self.verify.trim().is_empty()).then(|| {
            let key = digest(&self.verify);
            state
                .completed
                .chunks_exact(self.package.len())
                .take(usize::from(through))
                .filter_map(|jobs| jobs.last())
                .filter(|job| job.guest_check.as_ref() == Some(&key))
                .map(|job| job.stage)
                .collect()
        });
        let jobs: Vec<_> = state
            .completed
            .into_iter()
            .enumerate()
            .chain(state.ready)
            .take_while(|(index, _)| *index < total_jobs)
            .map(|(index, job)| JobStatus {
                stage: job.stage,
                package: job.package,
                version: self.package[index % self.package.len()].version.clone(),
                recipe_sha256: job.recipe,
                files: job.files,
                elapsed_ms: job.elapsed_ms,
            })
            .collect();
        let next = (prefix < total_jobs).then(|| {
            let p = &self.package[prefix % self.package.len()];
            PendingJob {
                stage: (prefix / self.package.len() + 1) as u8,
                package: p.name.clone(),
                version: p.version.clone(),
            }
        });
        Status {
            completed_jobs: jobs.len(),
            total_jobs,
            next,
            guest_checks_passed,
            archives: jobs.iter().map(|p| p.files.len()).sum(),
            archives_verified,
            fixed_seed: state.fixed_seed,
            jobs,
            image_digest: state.image_digest,
        }
    }

    /// Verify the seed identity, completed jobs and every archive through the
    /// requested stage without writing files or running a guest. [`Settings::jobs`]
    /// selects concurrent hashes for seeds and archives (default 1, maximum 16).
    ///
    /// # Errors
    /// The workspace is locked, incomplete or inconsistent.
    pub fn verify(&self, settings: &Settings, through: u8) -> Result<(), String> {
        self.verify_status(settings, through, false).map(drop)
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
        self.verify_status(settings, through, true)
            .map(|status| status.archives)
    }

    /// Verify the checkpoint and return the matching status snapshot while
    /// holding the same shared lock. Counts, jobs and guest check history
    /// cover only the requested stages. Set `partial` to accept an unfinished
    /// workspace as in [`Self::verify_recorded`].
    ///
    /// # Errors
    /// The workspace is locked, incomplete (unless allowed) or inconsistent.
    pub fn verify_status(
        &self,
        settings: &Settings,
        through: u8,
        partial: bool,
    ) -> Result<Status, String> {
        let target = self.validate(settings, through)?;
        let root = &settings.out_dir;
        let lock = fs::File::open(root).map_err(|e| format!("{}: {e}", root.display()))?;
        lock.try_lock_shared()
            .map_err(|e| format!("cannot lock bootstrap {}: {e}", root.display()))?;
        let (identity, _) = self.identity(settings, &target)?;
        let state = self.open_state(
            root,
            &root.join("bootstrap.json"),
            identity,
            settings.fixed_seed,
            true,
        )?;
        let required = usize::from(through) * self.package.len();
        if !partial && state.completed.len() < required {
            return Err(format!(
                "stage{through} incomplete: {} of {required} required package jobs recorded",
                state.completed.len() + state.ready.len()
            ));
        }
        for stage in 1..=through {
            let dir = root.join(format!("stage{stage}"));
            let produced = state.verify_archives(
                &self.package,
                stage,
                &dir,
                &target.platform,
                settings.jobs.unwrap_or(1),
            )?;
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
        Ok(self.summarize(state, through, true))
    }
}
