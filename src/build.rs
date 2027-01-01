//! Building a package: the common setup (directories, sandbox, settings),
//! and the `build.toml` pipeline — download, patch, import, configure,
//! compile, install with one of the engines, then finalize (fix ELF
//! interpreters, split into sub-packages, archive).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::Port;
use crate::image::Image;
use crate::plan::{self, Layout, Step};
use crate::recipe::{BuildConfig, Instructions, Metadata, Package};
use crate::util::{self, expand, filter_conditionals, glob_match};
use crate::vm::{ImageMount, Output, Root, Vm};
use crate::{fetch, info, sources};

/// Where the recipes repository is in the guest (as `common/build.sh` puts it).
pub const GUEST_RECIPES: &str = "/root/azusa-opensource-recipes";
/// The build directory in the guest: the image's `/build`.
pub const GUEST_BUILD: &str = "/build";
/// Where packages are written in the guest: the image's `/out`, copied to
/// [`Settings::out_dir`] after.
pub const GUEST_OUT: &str = "/tmp/apkg";
/// The image's directory mounted at [`GUEST_BUILD`].
pub const IMAGE_BUILD: &str = "/build";
/// The image's directory mounted at [`GUEST_OUT`].
pub const IMAGE_OUT: &str = "/out";

/// How to build. [`Settings::new`] gives the defaults; adjust the fields.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Settings {
    /// Target architecture, as Azusa names it (`amd64`, `arm64`, `386`, `arm`, `armv6`).
    pub arch: String,
    port: Option<Port>,
    /// Version to build; the latest when `None`.
    pub version: Option<String>,
    /// Build from the `.sh` script even when there is a `build.toml`.
    pub prefer_script: bool,
    /// Host directory receiving the `.squashfs` packages.
    pub out_dir: PathBuf,
    /// Host directory holding the builds' disk images, a sparse ext4 file
    /// each (`<package>-<version>.<arch>.<run>.ext4`), removed after the build
    /// unless [`Settings::keep`].
    pub build_root: PathBuf,
    /// The size of a build's disk image, in bytes: what the build can write
    /// at most. The file is sparse: it takes on the host's disk what's in it.
    pub disk_size: u64,
    /// Host directory for downloads and sandbox state.
    pub cache_dir: PathBuf,
    /// Keep the build's disk image afterwards.
    pub keep: bool,
    /// Use only cached packages and sources.
    pub offline: bool,
    /// Require pre-recorded SHA-256 or SHA3-256 hashes for declarative
    /// downloads and reject unexpected output package names.
    pub strict: bool,
    /// Permit an intentional build with no output files. Cannot be used in
    /// strict mode and never bypasses a recipe's output declarations.
    pub allow_empty: bool,
    /// Explicitly mirror verified upstream and fallback downloads to S3.
    pub upload_sources: bool,
    /// Requested guest CPUs. See [`Self::guest_cpus`] for the effective count.
    pub jobs: Option<usize>,
    /// Override the initial SOURCE_DATE_EPOCH in ordinary builds, plans and
    /// shells, in Unix seconds. Staged builds use their manifest's epoch.
    pub source_date_epoch: Option<u32>,
    /// Guest memory ceiling in GiB. Must be positive and fit in a u64 byte count.
    pub mem_gb: Option<u64>,
    /// Scripts: `DEBUG=1`, a shell in the sandbox when the build fails.
    pub debug: bool,
    /// Bootstrap mode: build on this distribution root instead of
    /// AzusaOS's, without apkg (the README's Bootstrap Mode): a registry
    /// reference, or `debian` / `alpine`.
    pub bootstrap: Option<String>,
    /// Assemble the whole guest from the unsigned packages, with no database
    /// or distribution root.
    pub unsigned_root: bool,
    /// Staged builds only. Use the same complete unsigned seed for every
    /// stage 1 job. This allows concurrent first-stage builds.
    pub fixed_seed: bool,
    /// Read-only source directory. Each supplied file needs a recorded strong digest.
    pub distfiles: Option<PathBuf>,
    /// Stage number and source epoch set by the three-stage builder. Keeps exports private.
    pub(crate) stage: Option<(u8, u64)>,
    /// One resolved image and tool layer shared by all stage 1 jobs.
    pub(crate) stage_root: Option<crate::bootstrap::DistroRoot>,
    /// Bootstrap mode: more of the distribution's packages to install with
    /// the build tools.
    pub bootstrap_packages: Vec<String>,
    /// Unsigned packages the build sees in `/pkg/main`, over the
    /// repository's (to build against packages not released yet): each a
    /// `<name>.<os>.<arch>.squashfs` image (as builds write them) or a
    /// directory of them. Nothing in them is verified.
    pub unsigned: Vec<PathBuf>,
}

/// Reserve a unique name even when the process id has been reused and an
/// earlier run kept its image. Also clean up after failures during VM setup.
struct RunPaths {
    state: PathBuf,
    image: PathBuf,
    keep: bool,
    handed_off: bool,
}

impl RunPaths {
    fn reserve(settings: &Settings, tag: &str, arch: &str) -> Result<Self, String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        if tag.is_empty() || tag.contains('/') {
            return Err(format!("invalid build name: {tag:?}"));
        }
        let states = settings.cache_dir.join("vm");
        for dir in [&states, &settings.build_root] {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!("{tag}.{arch}.{}-{id}", std::process::id());
            let state = states.join(&name);
            let image = settings.build_root.join(format!("{name}.ext4"));
            match fs::create_dir(&state) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("{}: {e}", state.display())),
                Ok(()) => {}
            }
            match fs::symlink_metadata(&image) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Self {
                        state,
                        image,
                        keep: settings.keep,
                        handed_off: false,
                    });
                }
                result => {
                    let _ = fs::remove_dir(&state);
                    result.map_err(|e| format!("{}: {e}", image.display()))?;
                }
            }
        }
    }
}

impl Drop for RunPaths {
    fn drop(&mut self) {
        if !self.handed_off {
            let _ = util::remove_all(&self.state);
            if !self.keep {
                let _ = fs::remove_file(&self.image);
            } else if self.image.exists() {
                info!("Build image kept: {}", self.image.display());
            }
        }
    }
}

impl Settings {
    /// The defaults for building for `arch`: the latest version, from
    /// `build.toml` when there is one, all host CPUs;
    /// * packages written to `$APKG_OUT`, else `/tmp/apkg`;
    /// * build images (a 128 GiB sparse ext4 file each) in
    ///   `$APKG_BUILD_DIR`, else `~/.cache/apkg-build/build`;
    /// * downloads and sandbox state under `~/.cache/apkg-build`
    ///   (`$XDG_CACHE_HOME` honored).
    pub fn new(arch: &str) -> Self {
        let cache_dir = default_cache_dir();
        let build_root = std::env::var_os("APKG_BUILD_DIR")
            .map_or_else(|| cache_dir.join("build"), PathBuf::from);
        let out_dir =
            std::env::var_os("APKG_OUT").map_or_else(|| PathBuf::from(GUEST_OUT), PathBuf::from);
        Self {
            arch: crate::vm::canonical_arch(arch).unwrap_or(arch).to_string(),
            port: None,
            version: None,
            prefer_script: false,
            out_dir,
            build_root,
            disk_size: crate::image::DEFAULT_SIZE,
            cache_dir,
            keep: false,
            offline: false,
            strict: false,
            allow_empty: false,
            upload_sources: false,
            jobs: None,
            source_date_epoch: None,
            mem_gb: None,
            debug: false,
            unsigned: Vec::new(),
            bootstrap: None,
            unsigned_root: false,
            fixed_seed: false,
            distfiles: None,
            stage: None,
            stage_root: None,
            bootstrap_packages: Vec::new(),
        }
    }

    /// Select a new package architecture with an explicit compatible guest ABI.
    pub fn for_port(port: Port) -> Self {
        let mut s = Self::new(&port.name);
        s.port = Some(port);
        s
    }

    /// CPU count shared by guest setup, NPROC and generated build commands.
    /// Defaults to host parallelism, constrained by nixvm's worker limit.
    #[must_use]
    pub fn guest_cpus(&self) -> usize {
        self.jobs
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from))
            .clamp(1, nixvm::resources::MAX_CPUS)
    }

    pub(crate) fn resolve(&self) -> Result<Port, String> {
        if self.mem_gb.is_some_and(|m| m == 0 || m > (u64::MAX >> 30)) {
            return Err("guest memory must be positive and fit in a 64-bit byte count".into());
        }
        match &self.port {
            Some(port) if port.name == self.arch => Ok(port.clone()),
            Some(_) => Err("the selected architecture disagrees with the port".into()),
            None => Port::builtin(&self.arch),
        }
    }

    // A minimal unsigned toolchain may have no generated locales.
    pub(crate) fn locale(&self) -> &'static str {
        if self.unsigned_root { "C" } else { "C.utf8" }
    }

    pub(crate) fn target(&self) -> Result<Port, String> {
        if self.allow_empty && self.strict {
            return Err("strict mode requires nonempty outputs".into());
        }
        let target = self.resolve()?;
        if self.unsigned_root {
            if self.bootstrap.is_some() || !self.bootstrap_packages.is_empty() {
                return Err("an unsigned root cannot use a distribution image or tools".into());
            }
            if self.unsigned.is_empty() {
                return Err("unsigned root requires package images".into());
            }
            return Ok(target);
        }
        if self.bootstrap.is_none() {
            if self.port.is_some() || target.abi.bootstrap_only {
                return Err(format!(
                    "{} requires --bootstrap or --unsigned-root",
                    target.name
                ));
            }
            if !self.bootstrap_packages.is_empty() {
                return Err("--bootstrap-pkg requires --bootstrap".into());
            }
        }
        Ok(target)
    }

    /// The sandbox for building `pkg`, its state under the cache directory.
    pub(crate) fn vm(&self, repo: &Path, pkg_tag: &str) -> Result<Vm, String> {
        let target = self.target()?;
        let arch = target.name.as_str();
        let mut run = RunPaths::reserve(self, pkg_tag, arch)?;
        let root = match &self.bootstrap {
            Some(image) => {
                let root = match &self.stage_root {
                    Some(root) => root.clone(),
                    None => crate::bootstrap::prepare_with_offline(
                        &crate::bootstrap::image_ref(image),
                        target.abi.name,
                        &self.bootstrap_packages,
                        &self.cache_dir,
                        self.offline,
                    )?,
                };
                let tools = Image::open_read_only(&root.tools)
                    .map_err(|e| format!("{}: {e}", root.tools.display()))?;
                let unsigned = self.local_packages(&target.platform)?;
                Root::Distro {
                    root,
                    tools,
                    unsigned,
                }
            }
            None if self.unsigned_root => Root::Unsigned {
                cpu: target.abi.cpu,
                unsigned: self.local_packages(&target.platform)?,
            },
            None => {
                let unsigned = self.link_unsigned(&run.state.join("unsigned"), &target.platform)?;
                Root::Azusa(crate::vm::open_db_with(
                    target.abi,
                    self.offline,
                    unsigned.as_deref(),
                )?)
            }
        };
        fs::create_dir_all(&self.out_dir)
            .map_err(|e| format!("{}: {e}", self.out_dir.display()))?;
        let image = Image::create(&run.image, self.disk_size)
            .map_err(|e| format!("{}: {e}", run.image.display()))?;
        ldconfig_stub(&image)?;
        if target.abi.name == "386" && self.bootstrap.is_some() {
            multilib_compilers(&image, &target.chost)?;
        }
        let image_mounts = vec![
            ImageMount {
                dir: IMAGE_BUILD.into(),
                guest: GUEST_BUILD.into(),
            },
            ImageMount {
                dir: IMAGE_OUT.into(),
                guest: GUEST_OUT.into(),
            },
        ];
        let bootstrap = matches!(root, Root::Distro { .. });
        let vm = Vm::new(
            root,
            target.abi.platform,
            &run.state,
            image,
            image_mounts,
            repo,
            self,
        )?;
        if bootstrap {
            let argv = [
                "/bin/sh".to_string(),
                "-c".into(),
                crate::bootstrap::SHIM.into(),
            ];
            let env = [
                format!("A={arch}"),
                format!("C={}", target.chost),
                "PATH=/usr/sbin:/usr/bin:/sbin:/bin".into(),
            ];
            vm.run("/", &argv, &env, Output::Inherit)
                .map_err(|e| format!("bootstrap shim: {e}"))?;
        }
        run.handed_off = true;
        Ok(vm)
    }

    fn local_packages(&self, platform: &str) -> Result<Vec<(String, PathBuf)>, String> {
        self.unsigned_images(platform)?
            .into_iter()
            .map(|p| {
                let name = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| format!("bad package name: {}", p.display()))?;
                Ok((name.to_string(), p))
            })
            .collect()
    }

    /// The [`Settings::unsigned`] images for `platform`, others left out
    /// with a note.
    pub(crate) fn unsigned_images(&self, platform: &str) -> Result<Vec<PathBuf>, String> {
        let mut images = Vec::new();
        for p in &self.unsigned {
            let p = fs::canonicalize(p).map_err(|e| format!("{}: {e}", p.display()))?;
            if p.is_dir() {
                let rd = fs::read_dir(&p).map_err(|e| format!("{}: {e}", p.display()))?;
                let mut found = Vec::new();
                for entry in rd {
                    let file = entry.map_err(|e| format!("{}: {e}", p.display()))?.path();
                    if file.extension().is_some_and(|x| x == "squashfs")
                        && file
                            .metadata()
                            .map_err(|e| format!("{}: {e}", file.display()))?
                            .is_file()
                    {
                        found.push(file);
                    }
                }
                found.sort();
                images.extend(found);
            } else if p.extension().is_some_and(|x| x == "squashfs") {
                images.push(p);
            } else {
                return Err(format!("{}: not a .squashfs package", p.display()));
            }
        }
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for img in images {
            let name = img.file_name().unwrap().to_string_lossy().into_owned();
            if !name
                .strip_suffix(".squashfs")
                .is_some_and(|stem| crate::vm::package_matches(stem, platform))
            {
                info!("Unsigned package {name} isn't for {platform}: left out");
                continue;
            }
            if !seen.insert(name.clone()) {
                return Err(format!("unsigned package {name} given twice"));
            }
            info!("Unsigned package: {name}");
            out.push(img);
        }
        Ok(out)
    }

    /// Links to the [`Settings::unsigned`] images in `dir`, made afresh,
    /// for apkg to serve; `None` when there are none. Images for another
    /// platform than `platform` are left out, with a note.
    fn link_unsigned(&self, dir: &Path, platform: &str) -> Result<Option<PathBuf>, String> {
        util::remove_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        if self.unsigned.is_empty() {
            return Ok(None);
        }
        let images = self.unsigned_images(platform)?;
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        for img in images {
            let link = dir.join(img.file_name().unwrap());
            std::os::unix::fs::symlink(&img, &link)
                .map_err(|e| format!("{}: {e}", link.display()))?;
        }
        Ok(Some(dir.to_path_buf()))
    }
}

/// A no-op `ldconfig` in `/build/bin`, first in the build's PATH (as the
/// QEMU guest had). Installs run a bare `ldconfig`, and the guest's
/// `/etc/ld.so.conf` names every package's library directory: it would
/// fetch thousands of packages. Archiving runs glibc's by its full path.
fn ldconfig_stub(image: &Image) -> Result<(), String> {
    let bin = format!("{IMAGE_BUILD}/bin");
    image
        .mkdir_all(&bin, 0o755)
        .and_then(|()| image.write(&format!("{bin}/ldconfig"), b"#!/bin/sh\nexit 0\n", 0o755))
        .map_err(|e| format!("{}: {e}", image.path().display()))
}

/// The Debian amd64 seed supplies both ABIs. Select its i386 tools for
/// ordinary calls and for recipes using the CHOST-prefixed names. These
/// wrappers are confined to the seed disk and never enter an unsigned root.
fn multilib_compilers(image: &Image, chost: &str) -> Result<(), String> {
    for tool in ["cc", "gcc", "cpp", "g++", "c++", "as", "ld", "ld.bfd"] {
        let flags = match tool {
            "as" => "--32",
            "ld" | "ld.bfd" => "-m elf_i386",
            _ => "-m32",
        };
        let script = format!("#!/bin/sh\nexec /usr/bin/{tool} {flags} \"$@\"\n");
        image
            .write(
                &format!("{IMAGE_BUILD}/bin/{tool}"),
                script.as_bytes(),
                0o755,
            )
            .and_then(|()| image.symlink(tool, &format!("{IMAGE_BUILD}/bin/{chost}-{tool}")))
            .map_err(|e| format!("installing i386 {tool}: {e}"))?;
    }
    Ok(())
}

/// `~/.cache/apkg-build` (`$XDG_CACHE_HOME/apkg-build`).
fn default_cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|h| h.join(".cache")))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("apkg-build")
}

/// A `build.toml` build in progress.
pub struct BuildEnv<'a> {
    pub pkg: &'a Package,
    pub settings: &'a Settings,
    pub vm: Vm,
    pub meta: Metadata,
    pub i: Instructions,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub pvrf: String,
    pub chost: String,
    pub libsuffix: String,
    pub vars: HashMap<String, String>,
    /// Guest paths.
    pub base: String,
    pub workdir: String,
    pub dist: String,
    pub temp: String,
    pub src: String,
}

/// The parts of a recipe resolved on the host before creating a sandbox.
/// Inspection and execution use the same version, variables and patch order.
pub(crate) struct Definition {
    pub sources: Vec<(String, Option<String>)>,
    pub file: &'static str,
    pub i: Instructions,
    pub base: String,
    pub vars: HashMap<String, String>,
    pub meta: Arc<Metadata>,
    pub ncpus: usize,
}

/// The subset of recipe variables independent of the guest and its environment.
pub(crate) fn version_vars(pkg: &Package, version: &str) -> HashMap<String, String> {
    let name = pkg.name();
    [
        ("P", format!("{name}-{version}")),
        ("PN", name.to_owned()),
        ("PF", format!("{name}-{version}")),
        ("CATEGORY", pkg.category().to_owned()),
        ("PV", version.to_owned()),
        ("PVR", version.to_owned()),
        ("PKG", format!("{}.{name}", pkg.category())),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect()
}

/// Read the active recipe and its metadata together. In particular, a
/// legacy YAML recipe embeds both in the same document.
pub(crate) struct Inputs {
    pub config: BuildConfig,
    meta: Arc<Metadata>,
    file: &'static str,
    epoch: OnceLock<String>,
}

impl Inputs {
    pub fn read(pkg: &Package) -> Result<Self, String> {
        let inputs = Self::read_for_refresh(pkg)?;
        sources::validate_hashes(&inputs.meta)?;
        Ok(inputs)
    }

    fn read_for_refresh(pkg: &Package) -> Result<Self, String> {
        if pkg.has_yaml() {
            let (config, meta) = crate::convert::read_yaml(pkg)?;
            Ok(Self {
                file: crate::recipe::BUILD_YAML,
                ..Self::toml(config, meta)
            })
        } else {
            Ok(Self::toml(pkg.read_config()?, pkg.read_metadata()?))
        }
    }

    pub fn toml(config: BuildConfig, meta: Metadata) -> Self {
        Self {
            config,
            meta: Arc::new(meta),
            file: crate::recipe::BUILD_TOML,
            epoch: OnceLock::new(),
        }
    }

    pub fn resolve(
        &self,
        pkg: &Package,
        settings: &Settings,
        check_only: bool,
    ) -> Result<Definition, String> {
        let Self {
            config,
            meta,
            file,
            epoch,
        } = self;
        let version = match &settings.version {
            Some(v) => v.clone(),
            None => config
                .versions
                .as_ref()
                .and_then(|v| v.latest())
                .ok_or_else(|| format!("no versions defined for {}", pkg.full_name))?
                .to_string(),
        };
        if version.is_empty() || version.contains('/') {
            return Err(format!("{}: invalid version {version:?}", pkg.full_name));
        }
        let mut i = config.instructions_for(&version).cloned().ok_or_else(|| {
            format!(
                "{}: no build rule in {file} matches version {version}",
                pkg.full_name
            )
        })?;
        let ncpus = settings.guest_cpus();
        let os = "linux";
        let target = settings.resolve()?;
        let arch = target.name;
        let (chost, libsuffix, bits) =
            (target.chost.as_str(), target.abi.libsuffix, target.abi.bits);
        let name = pkg.name();
        let pvrf = format!("{version}.{os}.{arch}");
        let base = format!("{GUEST_BUILD}/{name}-{version}");
        let workdir = format!("{base}/work");
        let dist = format!("{base}/dist");
        let temp = format!("{base}/temp");
        // A plain check does not display the epoch. Avoid forking git unless
        // a conditional or expansion could depend on it.
        let epoch = if let Some((_, epoch)) = settings.stage {
            Some(epoch.to_string())
        } else if let Some(value) = settings.source_date_epoch {
            Some(value.to_string())
        } else if check_only
            && !instruction_lists(&mut i)
                .into_iter()
                .flatten()
                .any(|s| s.contains("SOURCE_DATE_EPOCH"))
        {
            None
        } else {
            Some(
                epoch
                    .get_or_init(|| pkg.epoch_of(&pkg.dir.join(file)))
                    .clone(),
            )
        };
        let rel_dir = pkg.full_name.clone();
        let basedir = format!("{GUEST_RECIPES}/{rel_dir}");

        let mut vars = version_vars(pkg, &version);
        vars.extend([
            ("PVRF", pvrf),
            ("PVF", format!("{version}.{os}.{arch}")),
            ("WORKDIR", workdir.clone()),
            ("D", dist),
            ("T", temp),
            ("CHOST", chost.to_string()),
            ("ARCH", arch.clone()),
            ("OS", os.to_string()),
            ("NPROC", ncpus.to_string()),
            ("BITS", bits.to_string()),
            ("FILESDIR", format!("{basedir}/files")),
            ("LIBSUFFIX", libsuffix.to_string()),
            (
                "PATH",
                format!("{GUEST_BUILD}/bin:/pkg/main/azusa.symlinks.core.{os}.{arch}/bin:/usr/sbin:/usr/bin:/sbin:/bin"),
            ),
            ("PKG_CONFIG_LIBDIR", format!("/pkg/main/azusa.symlinks.core.{os}.{arch}/pkgconfig")),
            ("XDG_DATA_DIRS", "/usr/share".into()),
            // as common/init.sh has them, for hooks and its helpers
            ("LIB_SUFFIX", libsuffix.to_string()),
            ("CHPATH", workdir),
            ("BASEDIR", basedir),
            ("ROOTDIR", GUEST_RECIPES.to_string()),
            ("MULTILIB", if target.abi.name == "amd64" { "yes" } else { "no" }.to_string()),
            ("CPPFLAGS", "-pipe -Wall".into()),
            ("CMAKE_POLICY_VERSION_MINIMUM", "3.5".into()),
            ("LC_ALL", settings.locale().into()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v)));

        if let Some(value) = epoch {
            vars.insert("SOURCE_DATE_EPOCH".into(), value);
        }
        if let Some((stage, _)) = settings.stage {
            vars.insert("APKG_STAGE".into(), stage.to_string());
            vars.insert("BOOTSTRAP_ABI".into(), target.abi.name.into());
            vars.insert("BOOTSTRAP_GCC_OPTIONS".into(), target.gcc_options.join(" "));
            vars.insert("KERNEL_ARCH".into(), target.abi.kernel_arch.into());
            vars.insert("GLIBC_LOADER".into(), target.abi.loader.into());
        }
        if settings.unsigned_root {
            vars.insert("LD_LIBRARY_PATH".into(), "/lib64:/lib".into());
        }
        let requested_runtimes = !i.runtimes.is_empty();
        apply_conditionals(&mut i, &vars);
        if requested_runtimes && i.runtimes.is_empty() {
            return Err("no runtimes selected after applying conditions".into());
        }
        if i.engine.is_empty() {
            i.engine = if i.script.is_empty() { "auto" } else { "none" }.into();
        }
        add_python_import(&mut i);
        validate_instructions(&i, &vars)?;
        i.validate_outputs(settings.strict)?;
        let mut source_vars = vars.clone();
        apply_env(&mut source_vars, &i.env);
        // Expand dependency arguments in the same preliminary environment
        // as URLs. The final env still sees CPPFLAGS etc. from importpkg.
        for dependency in &mut i.import {
            let value = expand(dependency, &source_vars);
            if value.is_empty() || value.ends_with(':') {
                return Err(format!(
                    "incomplete import {dependency:?} expanded to {value:?}"
                ));
            }
            *dependency = value;
        }
        let mut names = std::collections::HashSet::new();
        let mut sources = Vec::with_capacity(i.source.len());
        for entry in &i.source {
            let source = expand(entry, &source_vars);
            let name = match source.strip_prefix("git+") {
                Some(spec) => {
                    if !spec
                        .rsplit_once('#')
                        .is_some_and(|(url, rev)| !url.is_empty() && !rev.is_empty())
                    {
                        return Err(format!("invalid source {source:?}, expected git+URL#ref"));
                    }
                    if settings.strict || settings.offline {
                        return Err("git+ sources are unavailable in strict or offline mode".into());
                    }
                    sources.push((source, None));
                    continue;
                }
                None if source == "pypi" || source.starts_with("pypi:") => {
                    let name = source.strip_prefix("pypi:").unwrap_or(pkg.name());
                    if name.is_empty() {
                        return Err("empty PyPI project name".into());
                    }
                    pypi_filename(name, &source_vars["PV"], meta)
                        .unwrap_or_else(|| format!("{}-{}.tar.gz", name, source_vars["PV"]))
                }
                None => {
                    let (url, name) = split_source(&source);
                    rsurl::Request::new("GET", &url)
                        .map_err(|e| format!("invalid source URL {url}: {e}"))?;
                    name
                }
            };
            validate_source_name(&source, &name)?;
            if settings.strict || settings.upload_sources {
                sources::require_hash(&name, meta.files.get(&name))?;
            }
            if !names.insert(name.clone()) {
                return Err(format!(
                    "{name}: duplicate download name, use `URL -> name`"
                ));
            }
            sources.push((source, Some(name)));
        }
        i.patches = patch_files(pkg, &i.patches)?;
        Ok(Definition {
            sources,
            file,
            i,
            base,
            vars,
            meta: Arc::clone(meta),
            ncpus,
        })
    }
}

fn add_python_import(i: &mut Instructions) {
    if i.engine == "python" && !i.import.iter().any(|m| m == PYTHON_IMPORT) {
        i.import.push(PYTHON_IMPORT.into());
    }
}

fn validate_engine_fields(i: &Instructions) -> Result<(), String> {
    if !i.post_load.is_empty() && !i.archive_load {
        return Err("post_load requires archive_load = true".into());
    }
    let engine = i.engine.as_str();
    if !i.runtimes.is_empty() {
        if !matches!(engine, "perl" | "python") {
            return Err("runtimes requires an explicit python or perl engine".into());
        }
        if !i.outputs.iter().any(|id| id == "mod") {
            return Err("runtimes requires mod in outputs".into());
        }
        let mut seen = std::collections::HashSet::new();
        for version in &i.runtimes {
            if version.split('.').count() != 3
                || !version
                    .split('.')
                    .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            {
                return Err(format!(
                    "invalid runtime {version:?}, expected a numeric version like 3.12.8"
                ));
            }
            if !seen.insert(version) {
                return Err(format!("duplicate runtime {version}"));
            }
        }
    }
    if engine != "none" && !i.script.is_empty() {
        return Err(format!("script requires engine none, got {engine}"));
    }
    if engine == "auto" {
        // Validate the engine-specific fields once detection has run.
        return Ok(());
    }
    let helper = matches!(engine, "none" | "python" | "perl" | "waf");
    for (invalid, field) in [
        (engine == "none" && !i.arguments.is_empty(), "arguments"),
        (helper && !i.compile_args.is_empty(), "compile_args"),
        (helper && !i.install_args.is_empty(), "install_args"),
        (helper && i.has_option("serial"), "serial"),
        (helper && i.has_option("no_install"), "no_install"),
    ] {
        if invalid {
            return Err(format!("{field} has no effect with engine {engine}"));
        }
    }
    if i.has_option("no_install") && !i.install_args.is_empty() {
        return Err("install_args has no effect with no_install".into());
    }
    if engine != "autoconf"
        && let Some(option) = i
            .options
            .iter()
            .find(|s| matches!(s.as_str(), "213" | "light" | "autoreconf" | "build_in_tree"))
    {
        return Err(format!("{option} requires engine autoconf, got {engine}"));
    }
    Ok(())
}

fn validate_instructions(i: &Instructions, vars: &HashMap<String, String>) -> Result<(), String> {
    const OPTIONS: &[&str] = &[
        "autoreconf",
        "light",
        "213",
        "build_in_tree",
        "serial",
        "no_install",
        "no_fixelf",
        "no_organize",
        "skip_symlinks",
        "keep_la_files",
        "no_extract",
    ];
    if i.engine != "auto" && !plan::ENGINES.contains(&i.engine.as_str()) {
        return Err(format!(
            "unsupported engine: {} (known: auto, {})",
            i.engine,
            plan::ENGINES.join(", ")
        ));
    }
    for opt in &i.options {
        if !OPTIONS.contains(&opt.as_str()) {
            return Err(format!(
                "unsupported option: {opt} (known: {})",
                OPTIONS.join(", ")
            ));
        }
    }
    validate_engine_fields(i)?;
    for value in [
        &i.source,
        &i.import,
        &i.env,
        &i.arguments,
        &i.compile_args,
        &i.install_args,
    ]
    .into_iter()
    .flatten()
    {
        util::validate_expansions(value)?;
    }
    for assignment in &i.env {
        let valid = assignment.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty()
                && !k.starts_with(|c: char| c.is_ascii_digit())
                && k.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
        });
        if !valid {
            return Err(format!(
                "invalid env entry {assignment:?}, expected KEY=value"
            ));
        }
    }
    if i.engine == "auto" && i.env.iter().any(|a| a.starts_with("S=")) {
        let mut env = vars.clone();
        apply_env(&mut env, &i.env);
        let s = &env["S"];
        if !s.is_empty()
            && ![GUEST_BUILD, GUEST_OUT]
                .iter()
                .any(|dir| Path::new(s).starts_with(dir))
        {
            return Err(format!(
                "cannot detect engine for S={s} outside {GUEST_BUILD} or {GUEST_OUT}"
            ));
        }
    }
    Ok(())
}

pub(crate) fn apply_env(vars: &mut HashMap<String, String>, env: &[String]) {
    for assignment in env {
        if let Some((k, raw)) = assignment.split_once('=') {
            let value = expand(raw, vars);
            vars.insert(k.to_string(), value);
        }
    }
}

fn instruction_lists(i: &mut Instructions) -> [&mut Vec<String>; 20] {
    [
        &mut i.env,
        &mut i.source,
        &mut i.source_script,
        &mut i.patches,
        &mut i.options,
        &mut i.outputs,
        &mut i.runtimes,
        &mut i.arguments,
        &mut i.compile_args,
        &mut i.install_args,
        &mut i.import,
        &mut i.prepare,
        &mut i.script,
        &mut i.configure_pre,
        &mut i.configure_post,
        &mut i.compile_pre,
        &mut i.compile_post,
        &mut i.install_pre,
        &mut i.install_post,
        &mut i.post_load,
    ]
}

fn apply_conditionals(i: &mut Instructions, v: &HashMap<String, String>) {
    for list in instruction_lists(i) {
        if list.is_empty() || !list.iter().any(|s| s.contains('?')) {
            continue;
        }
        *list = filter_conditionals(list, v);
    }
}

/// Expand each component separately so a glob never crosses a slash.
fn patch_files(pkg: &Package, patches: &[String]) -> Result<Vec<String>, String> {
    let files = pkg.dir.join("files");
    let mut out = Vec::new();
    for patch in patches {
        let mut found = vec![PathBuf::new()];
        for part in patch.split('/') {
            if part == ".." || part.is_empty() {
                return Err(format!("invalid patch path: {patch}"));
            }
            if !part.contains(['*', '[', '?']) {
                for p in &mut found {
                    p.push(part);
                }
                continue;
            }
            let mut next = Vec::new();
            for dir in &found {
                let root = files.join(dir);
                if !root.is_dir() {
                    continue;
                }
                let err = |e| format!("{}: {e}", root.display());
                for entry in fs::read_dir(&root).map_err(err)? {
                    let name = entry.map_err(err)?.file_name();
                    if glob_match(part, &name.to_string_lossy()) {
                        next.push(dir.join(name));
                    }
                }
            }
            found = next;
        }
        let mut found: Vec<String> = found
            .into_iter()
            .filter(|p| files.join(p).is_file())
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        if found.is_empty() {
            if patch.contains(['*', '[', '?']) {
                return Err(format!("no patch matches {patch} in {}", files.display()));
            }
            return Err(format!(
                "missing patch file: {}",
                files.join(patch).display()
            ));
        }
        found.sort_by(|a, b| util::compare_versions(a, b).then(a.cmp(b)));
        out.extend(found);
    }
    Ok(out)
}

impl<'a> BuildEnv<'a> {
    pub fn new(
        pkg: &'a Package,
        settings: &'a Settings,
        repo: &Path,
        inputs: Inputs,
    ) -> Result<Self, String> {
        let def = inputs.resolve(pkg, settings, false)?;
        drop(inputs);
        Self::from_definition(pkg, settings, repo, def)
    }

    fn from_definition(
        pkg: &'a Package,
        settings: &'a Settings,
        repo: &Path,
        definition: Definition,
    ) -> Result<Self, String> {
        let Definition {
            sources: _,
            i,
            base,
            vars,
            meta,
            file,
            ncpus,
        } = definition;
        let version = vars["PV"].clone();
        let vm = settings.vm(repo, &format!("{}-{version}", vars["PKG"]))?;
        info!(
            "Building from {file} in {base} with {ncpus} CPUs ({})",
            settings.build_root.display()
        );

        Ok(Self {
            pkg,
            settings,
            vm,
            meta: Arc::unwrap_or_clone(meta),
            i,
            version,
            os: vars["OS"].clone(),
            arch: vars["ARCH"].clone(),
            pvrf: vars["PVRF"].clone(),
            chost: vars["CHOST"].clone(),
            libsuffix: vars["LIBSUFFIX"].clone(),
            workdir: vars["WORKDIR"].clone(),
            dist: vars["D"].clone(),
            temp: vars["T"].clone(),
            vars,
            base,
            src: String::new(),
        })
    }

    pub fn var(&self, k: &str) -> &str {
        self.vars.get(k).map_or("", String::as_str)
    }

    pub fn expand(&self, s: &str) -> String {
        expand(s, &self.vars)
    }

    /// The build's disk.
    pub fn img(&self) -> &Image {
        self.vm.image()
    }

    /// The image's path of guest path `p` (in the build or output directory).
    pub fn img_path(&self, p: &str) -> String {
        self.vm
            .image_path(p)
            .unwrap_or_else(|| panic!("{p} is not in the build's image"))
    }

    /// Copy the packages `made` (image paths) to [`Settings::out_dir`];
    /// returns their host paths.
    pub fn export(&self, made: &[String]) -> Result<Vec<PathBuf>, String> {
        crate::export::export(self.img(), made, self.settings)
    }

    /// `/pkg/main/{category}.{name}.{kind}.{pvrf}`.
    pub fn dir(&self, kind: &str) -> String {
        format!(
            "/pkg/main/{}.{}.{kind}.{}",
            self.pkg.category(),
            self.pkg.name(),
            self.pvrf
        )
    }

    pub fn full_env(&self) -> Vec<String> {
        let mut env = vec![
            "HOSTNAME=localhost".to_string(),
            format!("HOME={}", self.base),
        ];
        let mut keys: Vec<_> = self.vars.keys().collect();
        keys.sort();
        env.extend(keys.into_iter().map(|k| format!("{k}={}", self.vars[k])));
        env
    }

    pub fn run_in(&self, dir: &str, argv: &[String]) -> Result<(), String> {
        info!("build: running {}", argv.join(" "));
        self.vm.run(dir, argv, &self.full_env(), Output::Inherit)
    }

    pub fn run(&self, argv: &[&str]) -> Result<(), String> {
        let argv: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
        self.run_in("/", &argv)
    }

    /// Run a shell snippet with bash.
    pub fn sh_in(&self, dir: &str, script: &str) -> Result<(), String> {
        self.run_in(dir, &["/bin/bash".into(), "-c".into(), script.into()])
    }

    /// Run a shell snippet quietly and return its stdout.
    pub fn capture(&self, dir: &str, script: &str) -> Result<String, String> {
        let mut out = String::new();
        let argv = [
            "/bin/bash".to_string(),
            "-eo".into(),
            "pipefail".into(),
            "-c".into(),
            script.into(),
        ];
        self.vm
            .run(dir, &argv, &self.full_env(), Output::Capture(&mut out))?;
        Ok(out)
    }

    fn init_dir(&self) -> Result<(), String> {
        let base = self.img_path(&self.base);
        let img = self.img();
        img.remove_all(&base).map_err(|e| format!("{base}: {e}"))?;
        for sub in ["work", "dist", "temp"] {
            img.mkdir_all(&format!("{base}/{sub}"), 0o755)
                .map_err(|e| format!("{base}: {e}"))?;
        }
        Ok(())
    }

    fn apply_env(&mut self) {
        apply_env(&mut self.vars, &self.i.env);
        if let Some(s) = self.vars.get("S").filter(|s| !s.is_empty()) {
            self.src.clone_from(s);
        }
    }

    /// The whole build; returns the packages written to
    /// [`Settings::out_dir`]. The image goes afterwards, failed or not,
    /// unless [`Settings::keep`].
    pub fn build(&mut self) -> Result<Vec<PathBuf>, String> {
        let res = self.build_in_image().and_then(|made| self.export(&made));
        self.vm.cleanup(self.settings.keep);
        res
    }

    fn build_in_image(&mut self) -> Result<Vec<String>, String> {
        info!(
            "building version {} of {} using {}",
            self.version, self.pkg.full_name, self.i.engine
        );
        self.init_dir()?;

        // env, for the source URLs and $S; applied for good after the
        // imports, so that it can use what they set (and appends once)
        let before = self.vars.clone();
        self.apply_env();
        self.download()?;
        self.vars = before;
        self.vars.insert("S".into(), self.src.clone());

        self.apply_patches()?;
        if self.i.engine.is_empty() || self.i.engine == "auto" {
            let s = self.vm.image_path(&self.src).ok_or_else(|| {
                format!(
                    "cannot detect engine for S={} outside the build image",
                    self.src
                )
            })?;
            let (engine, opts) = plan::detect_engine(|f| self.img().exists(&format!("{s}/{f}")))
                .ok_or("could not detect build type")?;
            info!("detected build engine: {engine}");
            self.i.engine = engine.to_string();
            self.i.options.extend(opts.iter().map(|o| (*o).to_string()));
            validate_engine_fields(&self.i)?;
            add_python_import(&mut self.i);
        }
        self.do_import()?;
        self.apply_env();
        let prepare = self.i.prepare.clone();
        self.hooks(&self.src.clone(), &prepare)?;

        for phase in plan::PHASES {
            let steps = self.layout().phase(&self.i.engine, phase)?;
            self.run_steps(steps)?;
        }

        // python modules are only archived, as python_do_standard_package
        let python = self.i.engine == "python";
        if !python && !self.i.has_option("no_fixelf") {
            self.fix_elf()?;
        }
        if !python && !self.i.has_option("no_organize") {
            self.organize()?;
        }
        let mut out = self.archive()?;

        if self.i.archive_load && !self.i.post_load.is_empty() {
            self.vm.register_archives(&out)?;
            let post = self.i.post_load.clone();
            self.hooks(&self.src.clone(), &post)?;
            // again, with what post_load changed
            out = self.archive()?;
        }

        Ok(out)
    }

    /// What the engine needs to plan its steps.
    fn layout(&self) -> Layout<'_> {
        Layout {
            i: &self.i,
            vars: &self.vars,
            prefix: format!("/pkg/main/{}.{}", self.pkg.category(), self.pkg.name()),
            pvrf: &self.pvrf,
            src: &self.src,
            temp: &self.temp,
            dist: &self.dist,
            base: &self.base,
            chost: &self.chost,
            libsuffix: &self.libsuffix,
            ncpus: self.vm.ncpus(),
        }
    }

    fn run_steps(&mut self, steps: Vec<Step>) -> Result<(), String> {
        for step in steps {
            match step {
                Step::Run { dir, argv } => self.run_in(&dir, &argv)?,
                Step::Hooks { dir, scripts } => self.hooks(&dir, &scripts)?,
                Step::Set { key, value } => {
                    self.vars.insert(key, value);
                }
                Step::Write { path, text } => {
                    self.img()
                        .write(&self.img_path(&path), text.as_bytes(), 0o644)
                        .map_err(|e| format!("{path}: {e}"))?;
                }
                Step::Gnuconfig => self.update_gnuconfig()?,
            }
        }
        Ok(())
    }

    /// Run each hook in `dir` (see [`plan::HOOK_PRELUDE`]); the variables
    /// a hook exports stay set for what follows.
    fn hooks(&mut self, dir: &str, scripts: &[String]) -> Result<(), String> {
        for script in scripts {
            self.hook(dir, script)?;
        }
        Ok(())
    }

    fn hook(&mut self, dir: &str, script: &str) -> Result<(), String> {
        info!("build: running in {dir}: {}", script.trim());
        let env_out = format!("{}/.hook-env", self.base);
        let img_out = self.img_path(&env_out);
        let _ = self.img().remove(&img_out);
        let argv = [
            "/bin/bash".to_string(),
            "-c".into(),
            plan::hook_script(script, &env_out),
            format!("{}-{}.sh", self.pkg.name(), self.version),
        ];
        self.vm
            .run(dir, &argv, &self.full_env(), Output::Inherit)
            .map_err(|e| {
                let code = e.rsplit_once("exit code ").map_or("", |p| p.1);
                if code.is_empty() {
                    format!("hook failed: {e}")
                } else {
                    format!("hook `{}` failed with exit code {code}", first_line(script))
                }
            })?;
        let env = self
            .img()
            .read(&img_out)
            .map_err(|e| format!("hook environment: {e}"))?;
        let _ = self.img().remove(&img_out);
        plan::apply_hook_env(&mut self.vars, &env);
        if let Some(s) = self.vars.get("S").filter(|s| !s.is_empty()) {
            self.src.clone_from(s);
        }
        Ok(())
    }

    // ---- download -------------------------------------------------------

    fn source_list(&self) -> Result<Vec<String>, String> {
        let mut sources = self.i.source.clone();
        for script in self.i.source_script.clone() {
            let out = self
                .capture("/", &script)
                .map_err(|e| format!("source_script failed: {e}"))?;
            sources.extend(
                out.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(String::from),
            );
        }

        Ok(sources)
    }

    fn download(&mut self) -> Result<(), String> {
        let cache = sources::Cache {
            pkg: self.pkg,
            settings: self.settings,
            mode: sources::Mode::Normal,
        };
        let mut updates = Metadata::default();
        for entry in self.source_list()? {
            let u = self.expand(&entry);
            if let Some(git) = u.strip_prefix("git+") {
                if self.settings.strict || self.settings.offline {
                    return Err("git+ sources require network access and cannot be hash verified in strict mode".into());
                }
                self.fetch_git(git)?;
                continue;
            }
            let (name, source) = cache.get(&u, self.var("PV"), &self.meta, &mut updates)?;
            self.extract(&name, &source)?;
        }
        if !self.settings.strict {
            self.meta = sources::commit(self.pkg, &self.meta, updates)?;
        }
        if self.src.is_empty() {
            // nothing extracted to a directory: build in the work directory
            self.src.clone_from(&self.workdir);
            self.vars.insert("S".into(), self.src.clone());
        }
        Ok(())
    }

    /// Copy a downloaded file to the work directory and extract it there.
    fn extract(&mut self, fname: &str, tgt: &Path) -> Result<(), String> {
        let work_tgt = format!("{}/{fname}", self.img_path(&self.workdir));
        self.img()
            .copy_in(tgt, &work_tgt)
            .map_err(|e| format!("{work_tgt}: {e}"))?;
        if self.i.has_option("no_extract") {
            return Ok(());
        }
        let Some(cmd) = extract_cmd(fname) else {
            return Ok(());
        };
        info!("extracting {fname}...");
        self.run_in(&self.workdir, &cmd)
            .map_err(|e| format!("extracting {fname}: {e}"))?;
        if self.src.is_empty() {
            self.detect_src();
        }
        Ok(())
    }

    /// `git+URL#ref`: a checkout of `ref`, by the recipes' `fetchgit`
    /// (from the Azusa source cache when it has it), which sets `$S`.
    fn fetch_git(&mut self, spec: &str) -> Result<(), String> {
        let (url, rev) = spec
            .rsplit_once('#')
            .ok_or_else(|| format!("git+{spec}: no #ref (tag, branch or commit)"))?;
        let s_before = self.src.clone();
        self.src.clear();
        self.vars.remove("S");
        let script = format!(
            "fetchgit {} {}\nexport S",
            util::shell_quote(url),
            util::shell_quote(rev)
        );
        self.hook(&self.workdir.clone(), &script)?;
        if self.src.is_empty() || !s_before.is_empty() {
            // the first source's directory stays $S
            self.src = s_before;
            if self.src.is_empty() {
                self.detect_src();
            } else {
                self.vars.insert("S".into(), self.src.clone());
            }
        }
        Ok(())
    }

    fn detect_src(&mut self) {
        let work = self.img_path(&self.workdir);
        let dirs: Vec<String> = self
            .img()
            .read_dir(&work)
            .into_iter()
            .flatten()
            .filter(|(_, k)| *k == crate::image::Kind::Dir)
            .map(|(n, _)| n)
            .collect();
        if let Some(d) = dirs.first() {
            self.src = format!("{}/{d}", self.workdir);
            self.vars.insert("S".into(), self.src.clone());
        }
    }

    fn apply_patches(&self) -> Result<(), String> {
        for patch in &self.i.patches {
            info!("Applying patch {patch}");
            let p = format!("{}/{patch}", self.var("FILESDIR"));
            let q = util::shell_quote(&p);
            self.sh_in(
                &self.src,
                &format!(
                    "for l in 1 0 2; do patch -p$l -Nt -i {q} && exit 0; done; echo 'Failed to apply patch' >&2; exit 1"
                ),
            )?;
        }
        Ok(())
    }

    /// `importpkg` the imports: the recipes' own, so that `CPPFLAGS`,
    /// `LDFLAGS`, `PKG_CONFIG_PATH`, `CMAKE_PREFIX_PATH`, … are set as
    /// scripts get them.
    fn do_import(&mut self) -> Result<(), String> {
        if self.i.import.is_empty() {
            return Ok(());
        }
        let names: Vec<String> = self.i.import.iter().map(|s| util::shell_quote(s)).collect();
        self.hook("/", &format!("importpkg {}", names.join(" ")))
    }

    /// Replace the `config.sub`/`config.guess` of the sources with current
    /// ones.
    fn update_gnuconfig(&self) -> Result<(), String> {
        let work = self.img_path(&self.workdir);
        let flist = self
            .img()
            .find_files(&work, &["config.sub", "config.guess"]);
        if flist.is_empty() {
            return Ok(());
        }
        let mut script = String::from("set -e\n");
        for f in &flist {
            info!("upgrading {f}");
            let base = f.rsplit('/').next().unwrap_or(f);
            script.push_str(&format!(
                "cp -f /pkg/main/sys-devel.gnuconfig.core/share/gnuconfig/{base} {}\n",
                util::shell_quote(&format!("{}/{f}", self.workdir))
            ));
        }
        self.sh_in("/", &script)
    }
}

/// Explicitly replace the selected recipe's source hashes from upstream.
/// Only a dynamic source list requires a VM. No sources are extracted and
/// no configure, build or install commands are executed.
pub fn refresh_hashes(repo: &Path, name: &str, settings: &Settings) -> Result<(), String> {
    if settings.offline || settings.strict || settings.upload_sources || settings.prefer_script {
        return Err(
            "refresh-hashes requires an online declarative recipe without strict or upload mode"
                .into(),
        );
    }
    let pkg = Package::find(repo, name)?;
    if !pkg.has_config() {
        return Err("refresh-hashes requires a build.toml or build.yaml recipe".into());
    }
    settings.target()?;
    // A refresh must be able to repair malformed digest strings.
    let mut def = Inputs::read_for_refresh(&pkg)?.resolve(&pkg, settings, false)?;
    let (vars, meta, entries) = if def.i.source_script.is_empty() {
        apply_env(&mut def.vars, &def.i.env);
        (def.vars, Arc::unwrap_or_clone(def.meta), def.i.source)
    } else {
        let mut env = BuildEnv::from_definition(&pkg, settings, repo, def)?;
        let result = env.init_dir().and_then(|()| {
            env.apply_env();
            env.source_list()
        });
        env.vm.cleanup(settings.keep);
        (env.vars, env.meta, result?)
    };
    let cache = sources::Cache {
        pkg: &pkg,
        settings,
        mode: sources::Mode::Refresh,
    };
    let mut updates = Metadata::default();
    for entry in entries {
        let u = expand(&entry, &vars);
        if u.starts_with("git+") {
            return Err("Git checkouts have no downloadable file hash".into());
        }
        cache.get(&u, &vars["PV"], &meta, &mut updates)?;
    }
    if updates.files.is_empty() {
        return Err(format!("{name}: no downloadable sources"));
    }
    sources::commit(&pkg, &meta, updates)?;
    Ok(())
}

impl sources::Cache<'_> {
    pub(crate) fn get(
        &self,
        source: &str,
        pv: &str,
        meta: &Metadata,
        updates: &mut Metadata,
    ) -> Result<(String, PathBuf), String> {
        let (url, name) = self.resolve_source(source, pv, meta)?;
        if updates.files.contains_key(&name) {
            return Err(format!(
                "{name}: duplicate download name, use `URL -> name`"
            ));
        }
        let downloaded = self.obtain(&url, &name, meta.files.get(&name))?;
        updates.files.insert(name.clone(), downloaded.info);
        Ok((name, downloaded.path))
    }

    pub(crate) fn resolve_source(
        &self,
        source: &str,
        pv: &str,
        meta: &Metadata,
    ) -> Result<(String, String), String> {
        let (url, name) = if source == "pypi" || source.starts_with("pypi:") {
            self.pypi_source(
                source.strip_prefix("pypi:").unwrap_or(self.pkg.name()),
                pv,
                meta,
            )?
        } else {
            split_source(source)
        };
        validate_source_name(source, &name)?;
        Ok((url, name))
    }

    /// The source release of PyPI project `name` at `$PV`: (URL, file).
    fn pypi_source(
        &self,
        name: &str,
        pv: &str,
        meta: &Metadata,
    ) -> Result<(String, String), String> {
        let first = name.chars().next().unwrap_or('_');
        let fallback = |f: &str| format!("https://pypi.org/packages/source/{first}/{name}/{f}");
        // known from metadata.toml: no need to ask
        if self.mode != sources::Mode::Refresh
            && let Some(f) = pypi_filename(name, pv, meta)
        {
            return Ok((fallback(&f), f));
        }
        if self.settings.offline || self.settings.strict {
            let f = format!("{name}-{pv}.tar.gz");
            return Ok((fallback(&f), f));
        }
        let api = format!("https://pypi.org/pypi/{name}/{pv}/json");
        info!("Looking up {name} {pv} on PyPI");
        let body = fetch::get(&api)?.ok_or_else(|| format!("{api}: not found"))?;
        match pypi_sdist(&body) {
            Some(url) => {
                let f = split_source(&url).1;
                Ok((url, f))
            }
            None => {
                let f = format!("{name}-{pv}.tar.gz");
                Ok((fallback(&f), f))
            }
        }
    }
}

fn validate_source_name(source: &str, name: &str) -> Result<(), String> {
    if matches!(name, "" | "." | "..") || name.contains('/') {
        return Err(format!(
            "invalid source file name in {source:?}, use URL -> name"
        ));
    }
    Ok(())
}

fn pypi_filename(name: &str, pv: &str, meta: &Metadata) -> Option<String> {
    let normalized = name.replace(['-', '.'], "_");
    meta.files
        .keys()
        .find(|f| {
            [name, normalized.as_str()].iter().any(|n| {
                f.strip_prefix(&format!("{n}-{pv}."))
                    .is_some_and(|ext| ["tar.gz", "zip", "tar.bz2", "tar.xz"].contains(&ext))
            })
        })
        .cloned()
}

/// What python engines import, as `python_do_standard_package` does.
const PYTHON_IMPORT: &str = "sys-libs/llvm-libunwind";

/// A `source` entry as (URL, file name): `URL -> name`, or the URL's last
/// path component.
pub(crate) fn split_source(u: &str) -> (String, String) {
    match u.split_once(" -> ") {
        Some((url, f)) => (url.trim().to_string(), f.trim().to_string()),
        None => {
            let path = u.split(['?', '#']).next().unwrap_or(u);
            let base = path.rsplit('/').next().unwrap_or(path);
            (u.to_string(), base.to_string())
        }
    }
}

/// The command extracting a downloaded file in the work directory.
fn extract_cmd(fname: &str) -> Option<Vec<String>> {
    let cmd: &[&str] = if glob_match("*.zip", fname) {
        &["unzip", "-q"]
    } else if ["*.tar.*", "*.tgz", "*.tbz2", "*.tbz", "*.txz", "*.tar"]
        .iter()
        .any(|p| glob_match(p, fname))
    {
        &["tar", "xf"]
    } else if glob_match("*.gz", fname) {
        &["gunzip"]
    } else if glob_match("*.xz", fname) {
        &["xz", "-d"]
    } else {
        return None;
    };
    let mut argv: Vec<String> = cmd.iter().map(|s| (*s).to_string()).collect();
    argv.push(fname.to_string());
    Some(argv)
}

/// The source distribution's URL in a PyPI JSON API answer.
fn pypi_sdist(json: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    v.get("urls")?
        .as_array()?
        .iter()
        .find(|u| u.get("packagetype").and_then(|t| t.as_str()) == Some("sdist"))?
        .get("url")?
        .as_str()
        .map(String::from)
}

/// A hook, short: its first line, and how many more there are.
fn first_line(s: &str) -> String {
    let s = s.trim();
    let mut lines = s.lines();
    let first = lines.next().unwrap_or(s);
    match lines.count() {
        0 => first.to_string(),
        n => format!("{first} …(+{n} lines)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_resource_bounds_match_the_sandbox() {
        let mut s = Settings::new("amd64");
        assert!((1..=nixvm::resources::MAX_CPUS).contains(&s.guest_cpus()));
        s.jobs = Some(0);
        assert_eq!(s.guest_cpus(), 1);
        s.jobs = Some(usize::MAX);
        assert_eq!(s.guest_cpus(), nixvm::resources::MAX_CPUS);
        for memory in [0, 1 << 34, u64::MAX] {
            s.mem_gb = Some(memory);
            assert!(s.target().unwrap_err().contains("guest memory"));
        }
        s.mem_gb = Some(u64::MAX >> 30);
        s.target().unwrap();
    }

    #[test]
    fn simultaneous_builds_and_kept_images_are_independent() {
        let root = std::env::temp_dir().join(format!("apkg-paths-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mut s = Settings::new("x86_64");
        assert_eq!(s.arch, "amd64");
        s.build_root = root.join("build");
        s.cache_dir = root.join("cache");
        s.keep = true;
        let first = RunPaths::reserve(&s, "demo", &s.arch).unwrap();
        let kept = first.image.clone();
        fs::write(&kept, b"keep").unwrap();
        s.keep = false;
        let second = RunPaths::reserve(&s, "demo", &s.arch).unwrap();
        assert_ne!(first.state, second.state);
        assert_ne!(kept, second.image);
        fs::write(&second.image, b"discard").unwrap();
        drop(first);
        assert!(second.state.is_dir());
        drop(second);
        assert_eq!(fs::read_dir(s.cache_dir.join("vm")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(s.build_root).unwrap().count(), 1);
        assert_eq!(fs::read(kept).unwrap(), b"keep");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sources() {
        for tail in ["?redirect=/stable/current", "#/download", "?x=1#fragment/"] {
            let url = format!("https://example.org/file.tar.gz{tail}");
            assert_eq!(split_source(&url), (url, "file.tar.gz".into()));
        }
        assert_eq!(
            split_source("https://x/a/b-1.tar.gz?raw=1"),
            ("https://x/a/b-1.tar.gz?raw=1".into(), "b-1.tar.gz".into())
        );
        assert_eq!(
            split_source("https://x/v1.zip -> b-1.zip"),
            ("https://x/v1.zip".into(), "b-1.zip".into())
        );
        assert_eq!(extract_cmd("a.tar.xz").unwrap(), ["tar", "xf", "a.tar.xz"]);
        assert_eq!(extract_cmd("a.zip").unwrap(), ["unzip", "-q", "a.zip"]);
        assert_eq!(extract_cmd("a.gz").unwrap(), ["gunzip", "a.gz"]);
        assert!(extract_cmd("a.patch").is_none());
    }

    #[test]
    fn hook_names() {
        assert_eq!(first_line(" make\n"), "make");
        assert_eq!(first_line("cd x\nmake\nmake install\n"), "cd x …(+2 lines)");
    }

    #[test]
    fn pypi_answer() {
        let json = br#"{"urls": [
            {"packagetype": "bdist_wheel", "url": "https://files/x-1-py3-none-any.whl"},
            {"packagetype": "sdist", "url": "https://files/x_y-1.tar.gz"}
        ]}"#;
        assert_eq!(pypi_sdist(json).unwrap(), "https://files/x_y-1.tar.gz");
        assert!(pypi_sdist(b"{}").is_none());
    }
}
