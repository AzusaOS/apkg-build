//! Run checks in package, version and target order. Keep parsed inputs for
//! one package at a time across the whole target matrix.
use super::{Definition, Inputs, Package, Script, Settings, checked_script};
use crate::recipe::discover;
use crate::util::compare_versions;
use serde::Serialize;
use std::path::{Path, PathBuf};

/// A local validation result. Failures are retained alongside successes.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct CheckResult {
    pub package: String,
    pub version: Option<String>,
    pub target: String,
    pub root: String,
    #[serde(flatten)]
    pub selection: Option<Selection>,
    pub error: Option<String>,
}

/// The inputs known before a guest is started.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct Selection {
    pub recipe: PathBuf,
    pub engine: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub runtimes: Vec<String>,
    pub rule: Option<String>,
    pub outputs: Vec<String>,
    pub options: Vec<String>,
    pub sources: Vec<Source>,
    pub source_scripts: Vec<String>,
    pub imports: Vec<String>,
    pub patches: Vec<String>,
}

/// An expanded recipe source and its local name when predictable.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct Source {
    pub source: String,
    pub file: Option<String>,
    pub size: Option<u64>,
    pub hashes: std::collections::BTreeMap<String, String>,
}

impl Selection {
    pub(super) fn from_definition(pkg: &Package, def: &Definition) -> Self {
        let i = &def.i;
        let sources = def
            .sources
            .iter()
            .map(|(source, file)| {
                let record = file.as_ref().and_then(|name| def.meta.files.get(name));
                Source {
                    source: source.clone(),
                    file: file.clone(),
                    size: record.map(|f| f.size),
                    hashes: record.map(|f| f.hashes.clone()).unwrap_or_default(),
                }
            })
            .collect();
        Self {
            recipe: pkg.dir.join(def.file),
            engine: i.engine.clone(),
            runtimes: i.runtimes.clone(),
            rule: Some(i.version.clone()),
            outputs: i.outputs.clone(),
            options: i.options.clone(),
            sources,
            source_scripts: i.source_script.clone(),
            imports: i.import.clone(),
            patches: i.patches.clone(),
        }
    }

    pub(super) fn script(script: &Script) -> Self {
        Self {
            recipe: script.path.clone(),
            engine: "script".into(),
            runtimes: vec![],
            rule: None,
            outputs: vec![],
            options: vec![],
            sources: vec![],
            source_scripts: vec![],
            imports: vec![],
            patches: vec![],
        }
    }
}

fn versions(inputs: &Inputs, settings: &Settings, all: bool) -> Vec<Option<String>> {
    if let Some(version) = &settings.version {
        return vec![Some(version.clone())];
    }
    if let Some(v) = &inputs.config.versions {
        if !all {
            return vec![v.latest().map(str::to_owned)];
        }
        let mut versions = v.list.clone();
        if !v.stable.is_empty() {
            versions.push(v.stable.clone());
        }
        versions.sort_by(|a, b| compare_versions(a, b).then(a.cmp(b)));
        versions.dedup();
        if !versions.is_empty() {
            return versions.into_iter().map(Some).collect();
        }
    }
    vec![None]
}

/// Check a named package or every active package in the default bulk
/// categories (`None`). Each target uses the same version and script
/// selection. The `all_versions` flag visits listed and stable versions or
/// all script revisions, without guessing versions for wildcard rules.
/// The first target's explicit [`Settings::jobs`] controls package workers
/// (default 1, maximum 16). With a single package, each target can use
/// its own worker budget to verify local source files.
///
/// # Errors
/// Discovery or target selection failed. Per-recipe errors are in the rows.
pub fn check_many(
    repo: &Path,
    name: Option<&str>,
    targets: &[Settings],
    all_versions: bool,
) -> Result<Vec<CheckResult>, String> {
    let first = targets.first().ok_or("choose at least one target")?;
    if all_versions && first.version.is_some() {
        return Err("all versions and an explicit version are incompatible".into());
    }
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let mut matrix = Vec::new();
    for s in targets {
        if s.version != first.version || s.prefer_script != first.prefer_script {
            return Err("use the same version and script selection for every target".into());
        }
        let platform = s.target()?.platform;
        let mut s = s.clone();
        // A cache check also uses jobs for parallel I/O. Preserve an
        // implicit setting so it keeps the same default as a single check.
        if !s.offline {
            s.jobs.get_or_insert(cpus);
        }
        matrix.push((s, platform));
    }
    let packages = if let Some(name) = name {
        vec![Package::find(repo, name)?]
    } else {
        discover(repo, &[])?
    };
    let workers = first.jobs.unwrap_or(1).clamp(1, 16).min(packages.len());
    let check =
        |batch: &[Package]| check_batch(batch, &matrix, all_versions, name.is_none(), workers);
    let rows = if workers > 1 {
        // Use small batches for local metadata. Hand out cache checks one
        // package at a time since file sizes can differ by orders of magnitude.
        let batch = if targets.iter().any(|s| s.offline) {
            1
        } else {
            packages.len().div_ceil(workers * 4)
        };
        let batches: Vec<_> = packages.chunks(batch).collect();
        crate::parallel::map(
            &batches,
            workers,
            |batch| batch.len() as u64,
            |batch| check(batch),
        )
        .into_iter()
        .flatten()
        .collect()
    } else {
        check(&packages)
    };
    if rows.is_empty() {
        return Err("no recipes matched".into());
    }
    Ok(rows)
}

fn check_batch(
    packages: &[Package],
    targets: &[(Settings, String)],
    all_versions: bool,
    skip_empty: bool,
    workers: usize,
) -> Vec<CheckResult> {
    let first = &targets[0].0;
    let mut matrix = targets.to_vec();
    let mut rows = Vec::new();
    for pkg in packages {
        let mut record = |settings: &Settings,
                          target: &str,
                          version: Option<String>,
                          result: Result<Selection, String>| {
            let (selection, error) = match result {
                Ok(selection) => (Some(selection), None),
                Err(e) => (None, Some(e)),
            };
            rows.push(CheckResult {
                package: pkg.full_name.clone(),
                version,
                target: target.to_string(),
                root: super::root_name(settings).to_owned(),
                selection,
                error,
            });
        };
        if !first.prefer_script && pkg.has_config() {
            let inputs = Inputs::read(pkg);
            let versions = match &inputs {
                Ok(inputs) => versions(inputs, first, all_versions),
                Err(_) => vec![first.version.clone()],
            };
            for version in versions {
                let mut checks = crate::distfiles::Checks::new(workers > 1);
                for (settings, target) in &mut matrix {
                    settings.version.clone_from(&version);
                    let selection = inputs
                        .as_ref()
                        .map_err(Clone::clone)
                        .and_then(|data| {
                            super::checked_definition(pkg, settings, data, &mut checks)
                        })
                        .map(|def| Selection::from_definition(pkg, &def));
                    record(settings, target, version.clone(), selection);
                }
            }
        } else {
            let scripts = pkg.scripts();
            // Category trees can contain metadata-only directories.
            if skip_empty && scripts.is_empty() {
                continue;
            }
            let selected = if all_versions && !scripts.is_empty() {
                scripts.iter().collect::<Vec<_>>()
            } else {
                crate::recipe::choose_script(&scripts, first.version.as_deref())
                    .into_iter()
                    .collect()
            };
            if selected.is_empty() {
                for (s, target) in &matrix {
                    record(
                        s,
                        target,
                        first.version.clone(),
                        Err(format!("{}: no matching build script", pkg.full_name)),
                    );
                }
            }
            for script in selected {
                for (s, target) in &matrix {
                    let selection = checked_script(script, s).map(|_| Selection::script(script));
                    record(s, target, Some(script.version.clone()), selection);
                }
            }
        }
    }
    rows
}
