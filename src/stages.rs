//! A self-contained three-stage build. Only [freezing](Manifest::freeze)
//! requires a recipes checkout. Builds run without an Azusa database and
//! only stage 1 may use the distribution toolchain.
mod fetch;
mod freeze;
mod preview;
mod rebuild;
mod status;
pub use preview::{PackagePlan, Preview, SourcePlan, StagePlan};
pub use status::{JobStatus, PendingJob, Status};

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::build::{BuildEnv, Settings, split_source};
use crate::recipe::{
    BuildConfig, FileInfo, Instructions, Metadata, Package, Versions, write_atomic,
};
use crate::{bootstrap, info, sources, vm::Output};

/// The source pins, build order and shell commands shipped with the binary.
pub const BASE: &str = include_str!("../bootstrap/base.toml");
const INIT: &str = include_str!("../bootstrap/init.sh");

/// Inputs for a staged build. Set the output workspace in [`Settings::out_dir`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    epoch: u64,
    #[serde(default)]
    verify: String,
    package: Vec<Entry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    sha256: Option<String>,
    outputs: Vec<String>,
    script: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extra_sources: Vec<Pin>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    source: String,
    size: u64,
    sha256: String,
}

impl Entry {
    fn sources(&self) -> impl Iterator<Item = &String> {
        self.source
            .iter()
            .chain(self.extra_sources.iter().map(|p| &p.source))
    }

    fn key(&self) -> Result<String, String> {
        serde_json::to_vec(self)
            .map(digest)
            .map_err(|e| e.to_string())
    }

    fn instructions(&self) -> Instructions {
        Instructions {
            version: self.version.clone(),
            engine: "none".into(),
            outputs: self.outputs.clone(),
            source: self.sources().cloned().collect(),
            script: vec![self.script.clone()],
            // The bootstrap scripts install into the final package locations.
            options: vec!["no_organize".into()],
            ..Instructions::default()
        }
    }

    fn metadata(&self) -> Result<Metadata, String> {
        let mut m = Metadata::default();
        let first = match (&self.source, self.size, &self.sha256) {
            (None, None, None) if self.extra_sources.is_empty() => return Ok(m),
            (Some(source), Some(size), Some(hash)) => (source, size, hash),
            _ => {
                return Err(format!(
                    "{}: source, size and sha256 must be supplied together",
                    self.name
                ));
            }
        };
        let extra = self
            .extra_sources
            .iter()
            .map(|p| (&p.source, p.size, &p.sha256));
        for (source, size, hash) in std::iter::once(first).chain(extra) {
            let (url, file) = split_source(source);
            if !url.starts_with("https://")
                || file.is_empty()
                || file.contains('/')
                || matches!(file.as_str(), "." | "..")
                || source.contains('$')
            {
                return Err(format!(
                    "{}: expected a literal HTTPS source and filename",
                    self.name
                ));
            }
            rsurl::Request::new("GET", &url).map_err(|e| format!("{url}: {e}"))?;
            let info = FileInfo {
                size,
                hashes: BTreeMap::from([("sha256".to_owned(), hash.clone())]),
                added: None,
            };
            sources::require_hash(&file, Some(&info))?;
            if m.files.insert(file.clone(), info).is_some() {
                return Err(format!("{}: duplicate source filename {file}", self.name));
            }
        }
        Ok(m)
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    identity: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fixed_seed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_digest: Option<String>,
    completed: Vec<Completed>,
    // Successful rebuilds beyond the first gap. The keys are absolute
    // zero-based job positions. A complete stage always has a dense prefix.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    ready: BTreeMap<usize, Completed>,
}

#[derive(Serialize, Deserialize)]
struct Completed {
    stage: u8,
    package: String,
    recipe: String,
    files: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    elapsed_ms: Option<u64>,
    // Only the last job in a stage carries the digest of the passing script.
    // Tying it to that job also invalidates it if the stage gets extended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guest_check: Option<String>,
}

fn digest(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn file_digest(path: &Path) -> Result<String, String> {
    let mut h = Sha256::new();
    let mut f = fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    io::copy(&mut f, &mut h).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(hex::encode(h.finalize()))
}

fn write(path: &Path, data: &[u8]) -> Result<(), String> {
    write_atomic(path, data).map_err(|e| format!("{}: {e}", path.display()))
}

fn mkdir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn component(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('.')
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._+".contains(&c))
}

fn valid_name(name: &str) -> bool {
    name.split_once('/')
        .is_some_and(|(c, n)| component(c) && component(n))
}

fn package_id(path: &Path) -> Option<String> {
    let [id, _] = bootstrap::aliases(path.file_stem()?.to_str()?)?;
    Some(id)
}

impl Manifest {
    /// Parse and validate the complete build order before making any changes.
    pub fn parse(text: &str) -> Result<Self, String> {
        let manifest: Self =
            toml::from_str(text).map_err(|e| format!("bootstrap manifest: {e}"))?;
        manifest.validate_entries()?;
        Ok(manifest)
    }

    /// Generate a standalone version of [`BASE`] with libxcrypt, Texinfo and
    /// gettext, plus Python's optional `_crypt` extension and guest checks.
    /// Pass the text to [`Self::parse`] or [`Self::export`].
    ///
    /// # Errors
    /// An embedded recipe, source pin or package order is invalid.
    pub fn extended() -> Result<String, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Extras {
            gcc_post_install: String,
            python_script: String,
            verify: String,
            package: Vec<Entry>,
        }
        let extra: Extras = toml::from_str(include_str!("../bootstrap/extra-packages.toml"))
            .map_err(|e| format!("bootstrap extras: {e}"))?;
        let mut manifest = Self::parse(BASE)?;
        let gcc = manifest
            .package
            .iter_mut()
            .find(|p| p.name == "sys-devel/gcc")
            .ok_or("missing GCC recipe")?;
        gcc.script.push('\n');
        gcc.script.push_str(&extra.gcc_post_install);
        let index = manifest
            .package
            .iter()
            .position(|p| p.name == "dev-lang/python")
            .ok_or("missing Python recipe")?;
        if !manifest.package[..index]
            .iter()
            .any(|p| p.name == "dev-lang/perl")
        {
            return Err("the extended toolchain requires Perl before Python".into());
        }
        // Reuse the same Python version, sources and outputs as the base.
        manifest.package[index].script = extra.python_script;
        manifest.package.splice(index..index, extra.package);
        manifest.verify.push('\n');
        manifest.verify.push_str(&extra.verify);
        manifest.validate_entries()?;
        toml::to_string_pretty(&manifest).map_err(|e| e.to_string())
    }

    /// Export a validated manifest, optionally selecting exact package names
    /// in the original build order. An empty selection exports the full text.
    /// A partial selection omits the full toolchain's guest verification.
    /// Dependencies are not inferred. Provide any missing tools in the seed.
    ///
    /// # Errors
    /// The input is invalid or a requested name is unknown or repeated.
    pub fn export(text: &str, names: &[String]) -> Result<String, String> {
        let mut manifest = Self::parse(text)?;
        if names.is_empty() {
            return Ok(text.to_owned());
        }
        let mut selected = BTreeSet::new();
        for name in names {
            if !selected.insert(name.as_str()) {
                return Err(format!("repeated bootstrap package: {name}"));
            }
        }
        let total = manifest.package.len();
        manifest
            .package
            .retain(|p| selected.remove(p.name.as_str()));
        if let Some(name) = selected.first() {
            return Err(format!("unknown bootstrap package: {name}"));
        }
        if manifest.package.len() == total {
            return Ok(text.to_owned());
        }
        // The original script expects the complete generation. Keep the
        // omission explicit in the exported file even when piped to disk.
        manifest.verify.clear();
        let subset = toml::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
        Ok(format!(
            "# Partial bootstrap. No full-stage guest check. Supply dependencies in the seed.\n{subset}"
        ))
    }

    // A freeze template can be incomplete. Check every executable manifest
    // here, including those constructed directly via Serde.
    fn validate_entries(&self) -> Result<(), String> {
        if self.package.is_empty() {
            return Err("empty bootstrap package list".into());
        }
        let mut seen = BTreeSet::new();
        for p in &self.package {
            if !valid_name(&p.name) || !component(&p.version) || p.script.trim().is_empty() {
                return Err(format!(
                    "invalid bootstrap package, version or script: {}",
                    p.name
                ));
            }
            if !seen.insert(p.name.replace('/', ".")) {
                return Err(format!("duplicate bootstrap package: {}", p.name));
            }
            p.instructions().validate_outputs(true)?;
            p.metadata()?;
        }
        Ok(())
    }

    fn validate(&self, settings: &Settings, through: u8) -> Result<crate::Port, String> {
        self.validate_entries()?;
        if !(1..=3).contains(&through) {
            return Err("choose a final stage from 1 to 3".into());
        }
        if settings.fixed_seed && !settings.unsigned_root {
            return Err("a fixed seed requires an unsigned root".into());
        }
        if settings.unsigned_root {
            settings.target()?;
        }
        if settings.prefer_script || settings.upload_sources || settings.allow_empty {
            return Err("the staged builder controls the root, sources and outputs".into());
        }
        settings.resolve()
    }

    fn seed(settings: &Settings) -> String {
        if settings.fixed_seed {
            "fixed unsigned seed".into()
        } else if settings.unsigned_root {
            "unsigned packages only".into()
        } else {
            bootstrap::image_ref(settings.bootstrap.as_deref().unwrap_or("debian"))
        }
    }

    /// Run every package once per stage, checking completed jobs on resume.
    /// A new run requires an empty output directory. Each stage after the
    /// first sees a frozen copy of the preceding stage's package list.
    pub fn run(&self, settings: &Settings, through: u8, resume: bool) -> Result<(), String> {
        self.run_with_jobs(settings, through, resume, 1)
    }

    /// Like [`Self::run`], with 1–16 concurrent packages in stages 2 and 3.
    /// Stage 1 runs sequentially unless [`Settings::fixed_seed`] is set.
    /// Each later guest sees only the preceding generation. Completed
    /// packages are checkpointed as soon as they finish.
    /// [`Settings::jobs`] limits CPUs per guest, not the number of packages.
    ///
    /// # Errors
    /// Invalid concurrency, configuration or checkpoint, or a failed build
    /// or guest check. Already running builds finish before the call returns.
    pub fn run_with_jobs(
        &self,
        settings: &Settings,
        through: u8,
        resume: bool,
        package_jobs: usize,
    ) -> Result<(), String> {
        self.run_batch(settings, through, resume, package_jobs, None)
            .map(drop)
    }

    /// Like [`Self::run_with_jobs`], optionally stop after a positive number
    /// of new package builds. Already recorded jobs do not count. Each stage
    /// still runs its checks as soon as all its packages are available.
    ///
    /// Returns `true` when the requested stage has passed, or `false` after
    /// a planned stop. Use `resume = true` to continue a stopped run.
    ///
    /// # Errors
    /// Invalid settings, limits or checkpoint, or a failed build or guest check.
    pub fn run_batch(
        &self,
        settings: &Settings,
        through: u8,
        resume: bool,
        package_jobs: usize,
        max_builds: Option<usize>,
    ) -> Result<bool, String> {
        let mut remaining = max_builds.unwrap_or(usize::MAX);
        if remaining == 0 {
            return Err("choose at least one package build".into());
        }
        if !(1..=16).contains(&package_jobs) {
            return Err("choose between 1 and 16 concurrent packages".into());
        }
        let target = self.validate(settings, through)?;
        let root = &settings.out_dir;
        mkdir(root)?;
        let lock = fs::File::open(root).map_err(|e| e.to_string())?;
        lock.try_lock()
            .map_err(|e| format!("cannot lock bootstrap {}: {e}", root.display()))?;
        let path = root.join("bootstrap.json");
        let (identity, seeds) = self.identity(settings, &target)?;
        let seed = Self::seed(settings);
        let mut state = self.open_state(root, &path, identity, settings.fixed_seed, resume)?;
        let repo = root.join(".recipes");
        mkdir(&repo.join("common"))?;
        write(&repo.join("common/init.sh"), INIT.as_bytes())?;
        let mut previous = seeds;
        let mut index = 0;
        for stage in 1..=through {
            let dir = root.join(format!("stage{stage}"));
            mkdir(&dir)?;
            let first = index;
            let end = first + self.package.len();
            let mut produced = state.verify_archives(
                &self.package,
                stage,
                &dir,
                &target.platform,
                settings.jobs.unwrap_or(1),
            )?;
            let todo: Vec<_> = (first..end)
                .filter(|&n| state.job(n).is_none())
                .take(remaining)
                .collect();
            remaining -= todo.len();
            let mut s = settings.clone();
            s.stage = Some((stage, self.epoch));
            s.unsigned_root = settings.unsigned_root || stage != 1;
            s.bootstrap = (!s.unsigned_root).then(|| seed.clone());
            s.out_dir = dir.clone();
            s.strict = true;
            let incremental = stage == 1 && !settings.fixed_seed;
            if incremental {
                if !s.unsigned_root && !todo.is_empty() {
                    let image = state.seed_reference(&seed)?;
                    let prepared = bootstrap::prepare_with_offline(
                        &image,
                        target.abi.name,
                        &s.bootstrap_packages,
                        &s.cache_dir,
                        s.offline,
                    )?;
                    if state
                        .image_digest
                        .as_ref()
                        .is_some_and(|d| *d != prepared.manifest_digest)
                    {
                        return Err("bootstrap image digest changed".into());
                    }
                    info!("Stage 1 image: {}", prepared.manifest_digest);
                    state.image_digest = Some(prepared.manifest_digest.clone());
                    state.save(&path)?;
                    s.stage_root = Some(prepared);
                }
                for n in todo {
                    // Replace seed packages with each fresh output in turn.
                    let rebuilt: BTreeSet<_> =
                        produced.iter().filter_map(|p| package_id(p)).collect();
                    s.unsigned.clone_from(&previous);
                    s.unsigned
                        .retain(|p| !package_id(p).is_some_and(|id| rebuilt.contains(&id)));
                    s.unsigned.extend(produced.iter().cloned());
                    let record = self.build_job(&repo, n, &s)?;
                    produced.extend(record.files.keys().map(|file| dir.join(file)));
                    state.completed.push(record);
                    state.save(&path)?;
                }
            } else if !todo.is_empty() {
                s.bootstrap_packages.clear();
                s.offline = stage > 1 || settings.offline;
                s.unsigned = previous;
                self.rebuild(&repo, &s, &path, &mut state, todo, package_jobs)?;
            }
            if state.completed.len() < end {
                return Ok(false);
            }
            if !incremental {
                // Restore the manifest's precedence regardless of finish order.
                produced = state.completed[first..end]
                    .iter()
                    .flat_map(|rec| rec.files.keys().map(|file| dir.join(file)))
                    .collect();
            }
            index = end;
            Self::check_files(stage, &dir, &produced)?;
            if !self.verify.trim().is_empty() {
                // A retry can fail or be interrupted. Clear the old result
                // before launching the guest, including on a partial resume.
                if state.completed[index - 1].guest_check.take().is_some() {
                    state.save(&path)?;
                }
                self.check_stage(settings, &repo, stage, &dir, &produced)?;
                state.completed[index - 1].guest_check = Some(digest(&self.verify));
                state.save(&path)?;
            }
            info!(
                "stage{stage} complete: {} unsigned packages in {}",
                produced.len(),
                dir.display()
            );
            previous = produced;
            if remaining == 0 && stage < through {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn identity(
        &self,
        settings: &Settings,
        target: &crate::Port,
    ) -> Result<(String, Vec<PathBuf>), String> {
        let seeds = settings.unsigned_images(&target.platform)?;
        if settings.unsigned_root && seeds.is_empty() {
            return Err(format!("no unsigned seed packages for {}", target.platform));
        }
        let seed_hashes = crate::parallel::try_map(
            &seeds,
            settings.jobs.unwrap_or(1),
            |p| p.metadata().map_or(0, |meta| meta.len()),
            |p| {
                let name = p
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| format!("bad package name: {}", p.display()))?;
                Ok((name.to_owned(), file_digest(p)?))
            },
        )?;
        let seed = Self::seed(settings);
        let identity = digest(
            serde_json::to_vec(&(
                (
                    &target.platform,
                    target.abi.name,
                    &target.chost,
                    &target.gcc_options,
                ),
                self.epoch,
                INIT,
                &seed,
                &settings.bootstrap_packages,
                seed_hashes,
            ))
            .map_err(|e| e.to_string())?,
        );
        Ok((identity, seeds))
    }

    fn open_state(
        &self,
        root: &Path,
        path: &Path,
        identity: String,
        fixed_seed: bool,
        resume: bool,
    ) -> Result<State, String> {
        let state = if resume {
            let state = State::read(path)?;
            if state.identity != identity || state.fixed_seed != fixed_seed {
                return Err(
                    "bootstrap target, seed, helper or epoch changed, use a fresh output directory"
                        .into(),
                );
            }
            state
        } else {
            if fs::read_dir(root)
                .map_err(|e| e.to_string())?
                .next()
                .is_some()
            {
                return Err(format!(
                    "{} is not empty, use --resume or choose another output directory",
                    root.display()
                ));
            }
            let state = State {
                identity,
                fixed_seed,
                ..State::default()
            };
            state.save(path)?;
            state
        };
        self.check_order(&state)?;
        Ok(state)
    }

    fn check_order(&self, state: &State) -> Result<(), String> {
        // Validate the entire recorded prefix, even if --through selects
        // fewer stages than a previous invocation. A truncated manifest must
        // not silently redefine the boundary between stages.
        let first_gap = state.completed.len();
        let current = first_gap / self.package.len();
        for (&index, done) in &state.ready {
            if current > 2
                || (current == 0 && !state.fixed_seed)
                || index <= first_gap
                || index / self.package.len() != current
                || done.guest_check.is_some()
            {
                return Err(format!("invalid partial checkpoint at job {index}"));
            }
        }
        for (i, done) in state
            .completed
            .iter()
            .enumerate()
            .chain(state.ready.iter().map(|(&i, d)| (i, d)))
        {
            let p = &self.package[i % self.package.len()];
            let stage = i / self.package.len() + 1;
            if stage > 3
                || usize::from(done.stage) != stage
                || done.package != p.name
                || done.recipe != p.key()?
            {
                return Err(format!(
                    "stage{stage} {}: completed recipe or order changed, use a new output directory",
                    p.name
                ));
            }
        }
        Ok(())
    }

    fn check_files(stage: u8, dir: &Path, produced: &[PathBuf]) -> Result<(), String> {
        let produced = produced.iter().collect::<BTreeSet<_>>();
        for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
            let file = entry.map_err(|e| e.to_string())?.path();
            if file.extension().is_some_and(|e| e == "squashfs") && !produced.contains(&file) {
                return Err(format!(
                    "untracked package in stage{stage}: {}",
                    file.display()
                ));
            }
        }
        Ok(())
    }

    /// Run this manifest's guest verification script against an independent
    /// set of [`Settings::unsigned`] images. The stage number sets `APKG_STAGE`.
    /// This runs offline without a checkpoint, distribution or recipes checkout.
    /// It does not check provenance, completeness or archive digests.
    ///
    /// # Errors
    /// Invalid stage or settings, no verification script, unusable package
    /// set or failed guest verification.
    pub fn test_root(&self, settings: &Settings, stage: u8) -> Result<(), String> {
        let mut s = settings.clone();
        s.unsigned_root = true;
        self.validate(&s, stage)?;
        if self.verify.trim().is_empty() {
            return Err("bootstrap manifest has no guest verification script".into());
        }
        let repo = s.cache_dir.join("empty-recipes");
        mkdir(&repo)?;
        self.check_stage(&s, &repo, stage, &repo, &s.unsigned)
    }

    fn check_stage(
        &self,
        settings: &Settings,
        repo: &Path,
        stage: u8,
        dir: &Path,
        produced: &[PathBuf],
    ) -> Result<(), String> {
        let mut s = settings.clone();
        s.stage = Some((stage, self.epoch));
        s.unsigned_root = true;
        s.bootstrap = None;
        s.bootstrap_packages.clear();
        s.unsigned = produced.to_vec();
        s.offline = true;
        s.out_dir = dir.to_owned();
        let target = s.target()?;
        let vm = s
            .vm(repo, "verify")
            .map_err(|e| format!("stage{stage} self-host check: {e}"))?;
        let check = vm.run(
            "/",
            &["/bin/bash".into(), "-ec".into(), self.verify.clone()],
            &[
                "PATH=/bin:/sbin".into(),
                "LD_LIBRARY_PATH=/lib64:/lib".into(),
                format!("APKG_STAGE={stage}"),
                format!("ARCH={}", target.name),
                format!("BOOTSTRAP_ABI={}", target.abi.name),
                format!("BOOTSTRAP_GCC_OPTIONS={}", target.gcc_options.join(" ")),
                format!("BITS={}", target.abi.bits),
                format!("CHOST={}", target.chost),
                format!("LIBSUFFIX={}", target.abi.libsuffix),
                format!("KERNEL_ARCH={}", target.abi.kernel_arch),
                format!("GLIBC_LOADER={}", target.abi.loader),
                "HOME=/root".into(),
            ],
            Output::Inherit,
        );
        vm.cleanup(s.keep);
        check.map_err(|e| format!("stage{stage} self-host check failed: {e}"))
    }

    fn build_one(&self, repo: &Path, p: &Entry, s: &Settings) -> Result<Vec<PathBuf>, String> {
        let pkg = Package {
            full_name: p.name.clone(),
            dir: repo.join(&p.name),
        };
        mkdir(&pkg.dir)?;
        let cfg = BuildConfig {
            versions: Some(Versions {
                list: vec![p.version.clone()],
                ..Versions::default()
            }),
            build: vec![p.instructions()],
        };
        let recipe = pkg.dir.join("build.toml");
        write(
            &recipe,
            toml::to_string_pretty(&cfg)
                .map_err(|e| e.to_string())?
                .as_bytes(),
        )?;
        let meta = p.metadata()?;
        pkg.save_metadata(&meta).map_err(|e| e.to_string())?;
        BuildEnv::new(&pkg, s, repo, crate::build::Inputs::toml(cfg, meta))?.build()
    }
}

impl State {
    fn read(path: &Path) -> Result<Self, String> {
        let data = fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
        serde_json::from_slice(&data).map_err(|e| format!("invalid bootstrap state: {e}"))
    }

    // The identity already checks the original user-facing reference.
    // Resolve a tag once. On resume, bypass even an updated local tag cache.
    fn seed_reference(&self, seed: &str) -> Result<String, String> {
        use nixvm::oci::Reference;
        let reference = Reference::parse(seed).map_err(|e| e.to_string())?;
        if reference.is_digest() {
            return Ok(seed.to_string());
        }
        if let Some(pin) = &self.image_digest {
            let pinned = Reference::parse(&format!("{seed}@{pin}"))
                .map_err(|e| format!("invalid checkpoint image digest: {e}"))?;
            return Ok(pinned.to_string());
        }
        if !self.completed.is_empty() {
            return Err("cannot resume incomplete stage 1 from a tag without a checkpoint image digest, use a fresh output directory".into());
        }
        Ok(seed.to_string())
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        write(
            path,
            &serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?,
        )
    }
}

impl Completed {
    fn files_to_verify(
        &self,
        entry: &Entry,
        dir: &Path,
        platform: &str,
    ) -> Result<Vec<(PathBuf, &str)>, String> {
        let suffix = format!(".{platform}.squashfs");
        let prefix = format!("{}.", self.package.replace('/', "."));
        let mut missing: BTreeSet<_> = entry.outputs.iter().collect();
        for name in self.files.keys() {
            let Some(id) = entry.outputs.iter().find(|id| {
                let base = format!("{prefix}{id}.{}", entry.version);
                name.strip_suffix(&suffix)
                    .and_then(|stem| stem.strip_prefix(&base))
                    .is_some_and(|rest| {
                        rest.is_empty()
                            || crate::finalize::runtime_variant(id, rest, &format!(".{platform}"))
                    })
            }) else {
                return Err(format!("invalid checkpoint filename {name}"));
            };
            missing.remove(id);
        }
        if !missing.is_empty() {
            return Err(format!("missing checkpoint outputs for {}", self.package));
        }
        self.files
            .iter()
            .map(|(file, expected)| {
                if !component(file) {
                    return Err(format!("invalid checkpoint filename {file}"));
                }
                Ok((dir.join(file), expected.as_str()))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serde_inputs_are_checked_before_creating_any_state() {
        let mut settings = Settings::new("amd64");
        settings.offline = true;
        settings.out_dir =
            std::env::temp_dir().join(format!("apkg-invalid-{}", std::process::id()));
        for package in [
            r#"[]"#,
            r#"[{"name":"foo/bar","outputs":["core"],"script":":"}]"#,
        ] {
            let m: Manifest =
                serde_json::from_str(&format!(r#"{{"epoch":0,"package":{package}}}"#)).unwrap();
            let expected = m.validate_entries().unwrap_err();
            assert_eq!(m.plan(&settings, 1).unwrap_err(), expected);
            assert_eq!(m.fetch(&settings).unwrap_err(), expected);
            assert_eq!(m.run(&settings, 3, false).unwrap_err(), expected);
            assert!(!settings.out_dir.exists());
        }
    }

    #[test]
    fn smoke_test_rebuilds_the_embedded_zlib_recipe() {
        let base = Manifest::parse(BASE).unwrap();
        let smoke =
            Manifest::parse(include_str!("../tests/fixtures/bootstrap-smoke.toml")).unwrap();
        let zlib_key = |m: &Manifest| {
            m.package
                .iter()
                .find(|p| p.name == "sys-libs/zlib")
                .unwrap()
                .key()
                .unwrap()
        };
        assert_eq!(
            zlib_key(&base),
            zlib_key(&smoke),
            "copy the updated zlib entry to tests/fixtures/bootstrap-smoke.toml"
        );
    }

    #[test]
    fn a_changed_patch_invalidates_the_completed_recipe() {
        let mut entry = Manifest::parse(BASE).unwrap().package.remove(0);
        entry.extra_sources = vec![Pin {
            source: "https://example.invalid/fix.patch".into(),
            size: 3,
            sha256: digest("abc"),
        }];
        let key = entry.key().unwrap();
        entry.extra_sources[0].sha256 = digest("xyz");
        assert_ne!(key, entry.key().unwrap());
        assert_eq!(
            entry.instructions().source.len(),
            entry.metadata().unwrap().files.len()
        );
    }

    #[test]
    fn bootstrap_support_follows_the_guest_targets() {
        let base = Manifest::parse(BASE).unwrap();
        for target in crate::vm::TARGETS {
            let mut settings = Settings::new(target.name);
            let plan = base.plan(&settings, 3).unwrap();
            assert_eq!(plan.matches("sys-apps/util-linux ").count(), 3);
            assert_eq!(target.cpu, target.distro.arch());
            assert_eq!(target.platform, format!("linux.{}", target.name));
            assert_eq!(target.personality.is_some(), target.bits == 32);
            settings.bootstrap = Some("debian".into());
            assert!(settings.target().is_ok());
            settings.bootstrap = None;
            settings.unsigned_root = true;
            settings.unsigned.push("seed".into());
            assert_eq!(settings.target().unwrap().platform, target.platform);
        }
    }

    #[test]
    fn checkpoints_reject_packages_of_another_platform() {
        let entry = Manifest::parse(BASE).unwrap().package.remove(0);
        let record = Completed {
            stage: 1,
            package: entry.name.clone(),
            recipe: entry.key().unwrap(),
            elapsed_ms: None,
            guest_check: None,
            files: BTreeMap::from([(
                format!("sys-libs.zlib.core.{}.linux.amd64.squashfs", entry.version),
                String::new(),
            )]),
        };
        let err = record
            .files_to_verify(&entry, Path::new("."), "linux.arm")
            .unwrap_err();
        assert!(err.contains("invalid checkpoint filename"), "{err}");
    }
}
