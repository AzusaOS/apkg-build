//! Prefetch or verify static declarative downloads without a guest.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::build::{Definition, Inputs, Settings, apply_env};
use crate::recipe::{FileInfo, Metadata, Package};
use crate::sources::{self, Cache};

/// One verified download. The path is in the builder cache or the explicitly
/// supplied distfiles directory.
#[derive(Clone, Debug, serde::Serialize)]
#[non_exhaustive]
pub struct Distfile {
    pub name: String,
    pub path: PathBuf,
    #[serde(flatten)]
    pub info: FileInfo,
}

/// Copy verified sources to a flat directory for `Settings::distfiles`.
/// Each file appears only after verification. Matching files are reused,
/// and an interrupted export can be repeated. The returned paths point at
/// the destination, in input order, including any repeated names.
///
/// # Errors
/// Missing digests, conflicting filenames, modified data or filesystem errors.
/// Already exported files remain available if a later copy fails.
pub fn export_distfiles(files: &[Distfile], dir: &Path) -> Result<Vec<Distfile>, String> {
    export_distfiles_with_jobs(files, dir, 1)
}

/// As [`export_distfiles`], using up to `jobs` concurrent copies and
/// verifications (1–16). Validate all names before starting any copies.
///
/// # Errors
/// The same errors as [`export_distfiles`]. Concurrent exports may finish
/// after a failure. Successfully verified files can be reused on retry.
pub fn export_distfiles_with_jobs(
    files: &[Distfile],
    dir: &Path,
    jobs: usize,
) -> Result<Vec<Distfile>, String> {
    let mut names = BTreeMap::new();
    let mut copies = Vec::new();
    for file in files {
        let name = file.name.as_str();
        if matches!(name, "" | "." | "..") || name.contains('/') {
            return Err(format!("invalid distfile name: {name:?}"));
        }
        sources::require_hash(name, Some(&file.info))?;
        let hash = file
            .info
            .hashes
            .get("sha256")
            .ok_or_else(|| format!("{name}: missing SHA-256"))?;
        if let Some(old) = names.insert(name, file) {
            if !old.info.hashes["sha256"].eq_ignore_ascii_case(hash) {
                return Err(format!("different sources share the filename {name}"));
            }
            if old.path == file.path && old.info == file.info {
                continue;
            }
        }
        copies.push(file);
    }
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    crate::parallel::try_map(
        &copies,
        jobs,
        |file| file.info.size,
        |file| copy_verified(file, dir, &dir.join(&file.name)),
    )?;
    Ok(files
        .iter()
        .map(|file| Distfile {
            name: file.name.clone(),
            path: dir.join(&file.name),
            info: file.info.clone(),
        })
        .collect())
}

fn copy_verified(file: &Distfile, dir: &Path, dest: &Path) -> Result<(), String> {
    let err = |e| format!("{}: {e}", dest.display());
    let check = |path: &Path| {
        sources::verify(path, &file.name, Some(&file.info), false)
            .map(drop)
            .map_err(|e| format!("{}: {e}", dest.display()))
    };
    if !dest.try_exists().map_err(err)? {
        // Use a private copy, never a link into the mutable source cache.
        let (tmp, mut out) = crate::fetch::Pending::new(dir).map_err(err)?;
        let mut input =
            fs::File::open(&file.path).map_err(|e| format!("{}: {e}", file.path.display()))?;
        std::io::copy(&mut input, &mut out).map_err(err)?;
        drop(out);
        check(&tmp.0)?;
        // An atomic no-clobber publish, even across concurrent invocations.
        match fs::hard_link(&tmp.0, dest) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(err(e)),
        }
    }
    if !fs::symlink_metadata(dest).map_err(err)?.is_file() {
        return Err(format!("{}: expected a regular file", dest.display()));
    }
    check(dest)
}

/// Obtain the selected version's static downloads without executing any
/// recipe code. An ordinary online fetch records hashes after the full set
/// succeeds. Offline and strict checks leave the checkout unchanged.
/// [`Settings::jobs`] controls parallel downloads and verification (default
/// one, capped at 16). The result follows declaration order.
///
/// # Errors
/// Invalid selection, shell-generated or Git sources, or any download or
/// verification error. This operation never publishes sources.
pub fn fetch_sources(
    repo: &Path,
    name: &str,
    settings: &Settings,
) -> Result<Vec<Distfile>, String> {
    if settings.prefer_script || settings.upload_sources {
        return Err("fetch requires a declarative recipe without source uploads".into());
    }
    settings.target()?;
    let pkg = Package::find(repo, name)?;
    if !pkg.has_config() {
        return Err(format!(
            "{}: fetch requires a build.toml or build.yaml recipe",
            pkg.full_name
        ));
    }
    let def = Inputs::read(&pkg)?.resolve(&pkg, settings, true)?;
    let mode = if settings.offline {
        sources::Mode::Check
    } else {
        sources::Mode::Normal
    };
    obtain(&pkg, settings, &def, mode, settings.jobs.unwrap_or(1))
}

#[derive(Eq, Hash, PartialEq)]
struct CheckKey {
    cache: PathBuf,
    distfiles: Option<PathBuf>,
    strict: bool,
    upload_sources: bool,
    sources: Vec<(String, Option<String>)>,
}

/// Reuse a local check only for the same package, version and parsed
/// metadata. The expanded URLs and local filenames include PyPI selection.
#[derive(Default)]
pub(crate) struct Checks {
    results: std::collections::HashMap<CheckKey, Result<(), String>>,
    parallel_packages: bool,
}

impl Checks {
    pub(crate) fn new(parallel_packages: bool) -> Self {
        Self {
            parallel_packages,
            ..Self::default()
        }
    }

    pub(crate) fn verify(
        &mut self,
        pkg: &Package,
        settings: &Settings,
        def: &Definition,
    ) -> Result<(), String> {
        if !settings.offline {
            return Ok(());
        }
        // Share the worker budget across packages or files, never both.
        // The recipe's NPROC still comes from the original settings.
        let jobs = if self.parallel_packages {
            1
        } else {
            settings.jobs.unwrap_or(1)
        };
        let check = || obtain(pkg, settings, def, sources::Mode::Check, jobs).map(drop);
        if !def.i.source_script.is_empty() {
            return check();
        }
        let key = CheckKey {
            cache: settings.cache_dir.clone(),
            distfiles: settings.distfiles.clone(),
            strict: settings.strict,
            upload_sources: settings.upload_sources,
            sources: def.sources.clone(),
        };
        self.results.entry(key).or_insert_with(check).clone()
    }
}

fn obtain(
    pkg: &Package,
    settings: &Settings,
    def: &Definition,
    mode: sources::Mode,
    jobs: usize,
) -> Result<Vec<Distfile>, String> {
    if !def.i.source_script.is_empty() {
        return Err("source_script needs a guest, cannot determine every download locally".into());
    }
    if def.sources.iter().any(|(_, file)| file.is_none()) {
        return Err("Git checkouts require a build, cannot prefetch them as distfiles".into());
    }
    let cache = Cache {
        pkg,
        settings,
        mode,
    };
    let mut vars = def.vars.clone();
    apply_env(&mut vars, &def.i.env);
    // Resolve actual PyPI filenames before starting concurrent transfers.
    // Two different declarations can resolve to the same local filename.
    let mut names = std::collections::HashSet::new();
    let mut tasks = Vec::with_capacity(def.sources.len());
    for (source, _) in &def.sources {
        let (url, name) = cache.resolve_source(source, &vars["PV"], &def.meta)?;
        if !names.insert(name.clone()) {
            return Err(format!(
                "{name}: duplicate download name, use `URL -> name`"
            ));
        }
        tasks.push((url, name));
    }
    let get = |(url, name): &(String, String)| {
        let file = cache.obtain(url, name, def.meta.files.get(name))?;
        Ok(Distfile {
            info: file.info,
            name: name.clone(),
            path: file.path,
        })
    };
    let files = if jobs <= 1 && !settings.offline {
        tasks.iter().map(get).collect::<Result<Vec<_>, String>>()?
    } else {
        let results = crate::parallel::map(
            &tasks,
            jobs,
            |(_, name)| def.meta.files.get(name).map_or(0, |info| info.size),
            get,
        );
        let mut files = Vec::with_capacity(results.len());
        let mut errors = Vec::new();
        for result in results {
            match result {
                Ok(file) => files.push(file),
                Err(e) => errors.push(e),
            }
        }
        if !errors.is_empty() {
            return Err(errors.join("\n"));
        }
        files
    };
    if !settings.offline && !settings.strict {
        let mut updates = Metadata::default();
        for file in &files {
            updates.files.insert(file.name.clone(), file.info.clone());
        }
        sources::commit(pkg, &def.meta, updates)?;
    }
    Ok(files)
}
