//! Structured, local preview of a staged build.
use super::{Manifest, Settings, split_source};
use crate::TargetInfo;
use serde::Serialize;
use std::path::PathBuf;

/// The same package order is used in each listed stage.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct Preview {
    pub target: TargetInfo,
    pub epoch: u64,
    pub out_dir: PathBuf,
    pub unsigned: Vec<PathBuf>,
    pub extra_packages: Vec<String>,
    pub stages: Vec<StagePlan>,
    pub packages: Vec<PackagePlan>,
    pub total_jobs: usize,
    /// Total declared archive sizes in one pass over the manifest. Does
    /// not account for repeated files or warm caches.
    pub source_bytes: u64,
    /// Number of distinct downloads, counting identical source pins once.
    pub unique_sources: usize,
    /// Sum of the distinct download sizes, before any cache hits.
    pub unique_source_bytes: u64,
    pub has_guest_verification: bool,
}

#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct StagePlan {
    pub stage: u8,
    pub root: String,
    pub offline: bool,
    pub out_dir: PathBuf,
}

#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct PackagePlan {
    pub package: String,
    pub version: String,
    pub outputs: Vec<String>,
    pub sources: Vec<SourcePlan>,
}

#[derive(Debug, PartialEq, Eq, Hash, Serialize)]
#[non_exhaustive]
pub struct SourcePlan {
    pub url: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

impl Manifest {
    /// Resolve the requested stages and pinned inputs without reading the
    /// source cache, resolving image tags or opening the output workspace.
    ///
    /// # Errors
    /// Invalid inputs, target, stage count or combined source size.
    pub fn preview(&self, settings: &Settings, through: u8) -> Result<Preview, String> {
        let target = self.validate(settings, through)?;
        let mut source_bytes = 0u64;
        let mut packages = Vec::with_capacity(self.package.len());
        for p in &self.package {
            let meta = p.metadata()?;
            let mut sources = Vec::new();
            for s in p.sources() {
                let (url, name) = split_source(s);
                let info = &meta.files[&name];
                source_bytes = source_bytes
                    .checked_add(info.size)
                    .ok_or("combined bootstrap source size exceeds u64")?;
                sources.push(SourcePlan {
                    url,
                    name,
                    size: info.size,
                    sha256: info.hashes["sha256"].clone(),
                });
            }
            packages.push(PackagePlan {
                package: p.name.clone(),
                version: p.version.clone(),
                outputs: p.outputs.clone(),
                sources,
            });
        }
        let unique: std::collections::HashSet<_> =
            packages.iter().flat_map(|p| &p.sources).collect();
        let unique_sources = unique.len();
        // This subset cannot overflow after checking the full sum above.
        let unique_source_bytes = unique.into_iter().map(|s| s.size).sum();
        let stages = (1..=through)
            .map(|stage| StagePlan {
                stage,
                root: if stage == 1 {
                    Self::seed(settings)
                } else {
                    format!("stage{} unsigned packages only", stage - 1)
                },
                offline: stage > 1 || settings.offline,
                out_dir: settings.out_dir.join(format!("stage{stage}")),
            })
            .collect();
        Ok(Preview {
            target: target.into(),
            epoch: self.epoch,
            out_dir: settings.out_dir.clone(),
            unsigned: settings.unsigned.clone(),
            extra_packages: settings.bootstrap_packages.clone(),
            total_jobs: usize::from(through) * packages.len(),
            stages,
            packages,
            source_bytes,
            unique_sources,
            unique_source_bytes,
            has_guest_verification: !self.verify.trim().is_empty(),
        })
    }

    /// Preview all jobs without fetching, writing files or starting a guest.
    pub fn plan(&self, settings: &Settings, through: u8) -> Result<String, String> {
        let preview = self.preview(settings, through)?;
        let target = preview.target;
        let mut lines = vec![format!(
            "{}, {} packages per stage, output {}",
            target.name,
            preview.packages.len(),
            preview.out_dir.display()
        )];
        lines.push(format!(
            "ABI {} ({} bit), compiler {}",
            target.abi, target.bits, target.chost
        ));
        for stage in preview.stages {
            lines.push(format!("stage{}  {}", stage.stage, stage.root));
            for pkg in &preview.packages {
                lines.push(format!(
                    "  {} {}  [{}]",
                    pkg.package,
                    pkg.version,
                    pkg.outputs.join(", ")
                ));
            }
        }
        Ok(lines.join("\n"))
    }
}
