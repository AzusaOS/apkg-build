//! Building a package: the common setup (directories, sandbox, settings),
//! and the `build.toml` pipeline — download, patch, import, configure,
//! compile, install with one of the engines, then finalize (fix ELF
//! interpreters, split into sub-packages, archive).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::recipe::{BuildConfig, FileInfo, Instructions, Metadata, Package};
use crate::util::{self, expand, filter_conditionals, glob_match, lexists};
use crate::vm::{HostMount, Output, Vm};
use crate::{fetch, info};

/// Where the recipes repository is in the guest (as `common/build.sh` puts it).
pub const GUEST_RECIPES: &str = "/root/azusa-opensource-recipes";
/// The build directory in the guest, a host directory.
pub const GUEST_BUILD: &str = "/build";
/// Where packages are written in the guest, a host directory.
pub const GUEST_OUT: &str = "/tmp/apkg";

/// How to build. [`Settings::new`] gives the defaults; adjust the fields.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Settings {
    /// Target architecture, as Azusa names it (`amd64`, `arm64`, `386`).
    pub arch: String,
    /// Version to build; the latest when `None`.
    pub version: Option<String>,
    /// Build from the `.sh` script even when there is a `build.toml`.
    pub prefer_script: bool,
    /// Host directory receiving the `.squashfs` packages.
    pub out_dir: PathBuf,
    /// Host directory mounted at `/build`.
    pub build_root: PathBuf,
    /// Host directory for downloads and sandbox state.
    pub cache_dir: PathBuf,
    /// Keep the build directory afterwards.
    pub keep: bool,
    /// Use only cached packages and sources.
    pub offline: bool,
    /// Guest CPUs (default: all of the host's).
    pub jobs: Option<usize>,
    /// Guest memory ceiling in GiB.
    pub mem_gb: Option<u64>,
    /// Scripts: `DEBUG=1`, a shell in the sandbox when the build fails.
    pub debug: bool,
    /// Unsigned packages the build sees in `/pkg/main`, over the
    /// repository's (to build against packages not released yet): each a
    /// `<name>.<os>.<arch>.squashfs` image (as builds write them) or a
    /// directory of them. Nothing in them is verified.
    pub unsigned: Vec<PathBuf>,
}

impl Settings {
    /// The defaults for building for `arch`: the latest version, from
    /// `build.toml` when there is one, all host CPUs;
    /// * packages written to `$APKG_OUT`, else `/tmp/apkg`;
    /// * `/build` from `$APKG_BUILD_DIR`, else `/build` if writable, else
    ///   `~/.cache/apkg-build/build`;
    /// * downloads and sandbox state under `~/.cache/apkg-build`
    ///   (`$XDG_CACHE_HOME` honored).
    pub fn new(arch: &str) -> Self {
        let cache_dir = default_cache_dir();
        let build_root = std::env::var_os("APKG_BUILD_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let b = Path::new(GUEST_BUILD);
                if writable_dir(b) {
                    b.to_path_buf()
                } else {
                    cache_dir.join("build")
                }
            });
        let out_dir =
            std::env::var_os("APKG_OUT").map_or_else(|| PathBuf::from(GUEST_OUT), PathBuf::from);
        Self {
            arch: arch.to_string(),
            version: None,
            prefer_script: false,
            out_dir,
            build_root,
            cache_dir,
            keep: false,
            offline: false,
            jobs: None,
            mem_gb: None,
            debug: false,
            unsigned: Vec::new(),
        }
    }

    /// The sandbox for building `pkg`, its state under the cache directory.
    pub fn vm(&self, repo: &Path, pkg_tag: &str) -> Result<Vm, String> {
        let target = crate::vm::arch_of(&self.arch)?;
        let state = self
            .cache_dir
            .join("vm")
            .join(format!("{pkg_tag}.{}", self.arch));
        let unsigned = self.link_unsigned(&state.join("unsigned"), target.platform)?;
        let az = crate::vm::open_db_with(target, self.offline, unsigned.as_deref())?;
        for d in [&self.out_dir, &self.build_root] {
            fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        ldconfig_stub(&self.build_root)?;
        let mounts = vec![
            // writable, but what a build writes there is dropped
            HostMount {
                host: repo.to_path_buf(),
                guest: GUEST_RECIPES.into(),
                read_only: false,
                scratch: true,
            },
            HostMount {
                host: self.build_root.clone(),
                guest: GUEST_BUILD.into(),
                read_only: false,
                scratch: false,
            },
            HostMount {
                host: self.out_dir.clone(),
                guest: GUEST_OUT.into(),
                read_only: false,
                scratch: false,
            },
        ];
        let mut vm = Vm::new(az, target.platform, &state, mounts)?;
        if let Some(j) = self.jobs {
            vm.set_ncpus(j);
        }
        if let Some(m) = self.mem_gb {
            vm.set_mem_bytes(m << 30);
        }
        Ok(vm)
    }

    /// Links to the [`Settings::unsigned`] images in `dir`, made afresh,
    /// for apkg to serve; `None` when there are none. Images for another
    /// platform than `platform` are left out, with a note.
    fn link_unsigned(&self, dir: &Path, platform: &str) -> Result<Option<PathBuf>, String> {
        util::remove_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        if self.unsigned.is_empty() {
            return Ok(None);
        }
        let mut images = Vec::new();
        for p in &self.unsigned {
            let p = fs::canonicalize(p).map_err(|e| format!("{}: {e}", p.display()))?;
            if p.is_dir() {
                let rd = fs::read_dir(&p).map_err(|e| format!("{}: {e}", p.display()))?;
                let mut found: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|f| f.extension().is_some_and(|x| x == "squashfs") && f.is_file())
                    .collect();
                found.sort();
                images.extend(found);
            } else if p.extension().is_some_and(|x| x == "squashfs") {
                images.push(p);
            } else {
                return Err(format!("{}: not a .squashfs package", p.display()));
            }
        }
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let suffix = format!(".{platform}.squashfs");
        for img in images {
            let name = img.file_name().unwrap().to_string_lossy().into_owned();
            if !name.ends_with(&suffix) {
                info!("Unsigned package {name} isn't for {platform}: left out");
                continue;
            }
            info!("Unsigned package: {name}");
            let link = dir.join(&name);
            if lexists(&link) {
                return Err(format!("unsigned package {name} given twice"));
            }
            std::os::unix::fs::symlink(&img, &link)
                .map_err(|e| format!("{}: {e}", link.display()))?;
        }
        Ok(Some(dir.to_path_buf()))
    }

    /// The host path of guest path `p`, when it is in a host directory.
    pub fn host_path(&self, p: &str) -> Option<PathBuf> {
        let under = |prefix: &str, host: &Path| {
            let rest = p.strip_prefix(prefix)?;
            (rest.is_empty() || rest.starts_with('/'))
                .then(|| host.join(rest.trim_start_matches('/')))
        };
        under(GUEST_BUILD, &self.build_root).or_else(|| under(GUEST_OUT, &self.out_dir))
    }
}

/// A no-op `ldconfig` in `/build/bin`, first in the build's PATH (as the
/// QEMU guest had). Installs run a bare `ldconfig`, and the guest's
/// `/etc/ld.so.conf` names every package's library directory: it would
/// fetch thousands of packages. Archiving runs glibc's by its full path.
fn ldconfig_stub(build_root: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let bin = build_root.join("bin");
    let ldconfig = bin.join("ldconfig");
    if ldconfig.exists() {
        return Ok(());
    }
    fs::create_dir_all(&bin).map_err(|e| format!("{}: {e}", bin.display()))?;
    fs::write(&ldconfig, "#!/bin/sh\nexit 0\n").map_err(|e| e.to_string())?;
    fs::set_permissions(&ldconfig, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())
}

/// `~/.cache/apkg-build` (`$XDG_CACHE_HOME/apkg-build`).
fn default_cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|h| h.join(".cache")))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("apkg-build")
}

fn writable_dir(p: &Path) -> bool {
    let probe = p.join(format!(".apkg-build-probe-{}", std::process::id()));
    fs::write(&probe, b"").is_ok_and(|()| fs::remove_file(&probe).is_ok())
}

/// `CHOST` and library suffix of an arch.
fn arch_info(arch: &str) -> Result<(&'static str, &'static str, u32), String> {
    match arch {
        "amd64" => Ok(("x86_64-pc-linux-gnu", "64", 64)),
        "arm64" => Ok(("aarch64-unknown-linux-gnu", "", 64)),
        "386" => Ok(("i686-pc-linux-gnu", "", 32)),
        _ => Err(format!("unsupported arch: {arch}")),
    }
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

impl<'a> BuildEnv<'a> {
    pub fn new(
        pkg: &'a Package,
        settings: &'a Settings,
        repo: &Path,
        config: BuildConfig,
    ) -> Result<Self, String> {
        let version = match &settings.version {
            Some(v) => v.clone(),
            None => config
                .versions
                .as_ref()
                .and_then(|v| v.latest())
                .ok_or_else(|| format!("no versions defined for {}", pkg.full_name))?
                .to_string(),
        };
        let meta = pkg.read_metadata()?;
        let os = "linux".to_string();
        let arch = settings.arch.clone();
        let (chost, libsuffix, bits) = arch_info(&arch)?;
        let name = pkg.name().to_string();
        let category = pkg.category().to_string();
        let pvr = version.clone(); // TODO revision
        let pvrf = format!("{pvr}.{os}.{arch}");
        let base = format!("{GUEST_BUILD}/{name}-{version}");
        let workdir = format!("{base}/work");
        let dist = format!("{base}/dist");
        let temp = format!("{base}/temp");
        let epoch = pkg.epoch_of(&pkg.dir.join(crate::recipe::BUILD_TOML));
        let rel_dir = pkg.full_name.clone();

        let vars: HashMap<String, String> = [
            ("P", format!("{name}-{version}")),
            ("PN", name.clone()),
            ("PF", format!("{name}-{version}")),
            ("CATEGORY", category.clone()),
            ("PV", version.clone()),
            ("PVR", pvr),
            ("PVRF", pvrf.clone()),
            ("PVF", format!("{version}.{os}.{arch}")),
            ("PKG", format!("{category}.{name}")),
            ("WORKDIR", workdir.clone()),
            ("D", dist.clone()),
            ("T", temp.clone()),
            ("CHOST", chost.to_string()),
            ("ARCH", arch.clone()),
            ("OS", os.clone()),
            ("BITS", bits.to_string()),
            ("FILESDIR", format!("{GUEST_RECIPES}/{rel_dir}/files")),
            ("LIBSUFFIX", libsuffix.to_string()),
            (
                "PATH",
                format!("{GUEST_BUILD}/bin:/pkg/main/azusa.symlinks.core.{os}.{arch}/bin:/usr/sbin:/usr/bin:/sbin:/bin"),
            ),
            ("PKG_CONFIG_LIBDIR", "/pkg/main/azusa.symlinks.core/pkgconfig".into()),
            ("XDG_DATA_DIRS", "/usr/share".into()),
            ("SOURCE_DATE_EPOCH", epoch),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();

        let i = config
            .instructions_for(&version)
            .cloned()
            .unwrap_or_else(|| Instructions {
                engine: "auto".into(),
                ..Instructions::default()
            });
        let vm = settings.vm(repo, &format!("{category}.{name}-{version}"))?;
        info!(
            "Using {base} as build directory ({})",
            settings.build_root.display()
        );

        Ok(Self {
            pkg,
            settings,
            vm,
            meta,
            i,
            version,
            os,
            arch,
            pvrf,
            chost: chost.to_string(),
            libsuffix: libsuffix.to_string(),
            vars,
            base,
            workdir,
            dist,
            temp,
            src: String::new(),
        })
    }

    pub fn var(&self, k: &str) -> &str {
        self.vars.get(k).map_or("", String::as_str)
    }

    fn append_var(&mut self, k: &str, val: &str, glue: &str) {
        match self.vars.get_mut(k) {
            Some(v) if !v.is_empty() => {
                v.push_str(glue);
                v.push_str(val);
            }
            _ => {
                self.vars.insert(k.to_string(), val.to_string());
            }
        }
    }

    pub fn expand(&self, s: &str) -> String {
        expand(s, &self.vars)
    }

    /// The host path of guest path `p` (in the build or output directory).
    pub fn host(&self, p: &str) -> PathBuf {
        self.settings
            .host_path(p)
            .unwrap_or_else(|| panic!("{p} is not in a host directory"))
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

    /// Run each hook command in `dir`.
    pub fn run_many_in(&self, dir: &str, cmds: &[String]) -> Result<(), String> {
        cmds.iter().try_for_each(|c| self.sh_in(dir, c))
    }

    /// Run a shell snippet quietly and return its stdout.
    pub fn capture(&self, dir: &str, script: &str) -> Result<String, String> {
        let mut out = String::new();
        let argv = ["/bin/bash".to_string(), "-c".into(), script.into()];
        self.vm
            .run(dir, &argv, &self.full_env(), Output::Capture(&mut out))?;
        Ok(out)
    }

    fn init_dir(&self) -> Result<(), String> {
        let base = self.host(&self.base);
        util::remove_all(&base).map_err(|e| format!("{}: {e}", base.display()))?;
        for sub in ["work", "dist", "temp"] {
            fs::create_dir_all(base.join(sub)).map_err(|e| format!("{}: {e}", base.display()))?;
        }
        Ok(())
    }

    fn apply_conditionals(&mut self) {
        let v = &self.vars;
        let i = &mut self.i;
        for list in [
            &mut i.env,
            &mut i.source,
            &mut i.source_script,
            &mut i.patches,
            &mut i.options,
            &mut i.arguments,
            &mut i.import,
            &mut i.configure_pre,
            &mut i.configure_post,
            &mut i.compile_pre,
            &mut i.compile_post,
            &mut i.install_pre,
            &mut i.install_post,
            &mut i.post_load,
        ] {
            *list = filter_conditionals(list, v);
        }
    }

    fn apply_env(&mut self) {
        for setv in self.i.env.clone() {
            let Some((k, v)) = setv.split_once('=') else {
                continue;
            };
            let v = self.expand(v);
            if k == "S" {
                self.src.clone_from(&v);
            }
            self.vars.insert(k.to_string(), v);
        }
    }

    /// The whole build.
    pub fn build(&mut self) -> Result<Vec<PathBuf>, String> {
        info!(
            "building version {} of {} using {}",
            self.version,
            self.pkg.full_name,
            if self.i.engine.is_empty() {
                "auto"
            } else {
                &self.i.engine
            }
        );
        self.init_dir()?;
        self.apply_conditionals();
        self.apply_env();
        self.download()?;
        self.apply_patches()?;
        self.do_import()?;
        // again: env may use ${S} (set by the download) or $CPPFLAGS (import)
        self.apply_env();

        if self.i.engine.is_empty() || self.i.engine == "auto" {
            let s = self.host(&self.src);
            let (engine, opts): (&str, &[&str]) = if s.join("CMakeLists.txt").exists() {
                ("cmake", &[])
            } else if s.join("meson_options.txt").exists() || s.join("meson.build").exists() {
                ("meson", &[])
            } else if s.join("configure").exists() {
                ("autoconf", &[])
            } else if s.join("configure.ac").exists() {
                ("autoconf", &["autoreconf"])
            } else {
                return Err("could not detect build type".into());
            };
            info!("detected build engine: {engine}");
            self.i.engine = engine.to_string();
            self.i.options.extend(opts.iter().map(|o| (*o).to_string()));
        }

        match self.i.engine.as_str() {
            "autoconf" => self.build_autoconf()?,
            "cmake" => self.build_cmake()?,
            "meson" => self.build_meson()?,
            "none" => self.build_none()?,
            e => return Err(format!("unsupported engine: {e}")),
        }

        self.fix_elf()?;
        if !self.i.has_option("no_organize") {
            self.organize()?;
        }
        let mut out = self.archive()?;

        if self.i.archive_load {
            self.load_archive()?;
            let post = self.i.post_load.clone();
            self.run_many_in(&self.src.clone(), &post)?;
            // again, with what post_load changed
            out = self.archive()?;
        }

        if !self.settings.keep {
            let _ = util::remove_all(&self.host(&self.base));
        }
        self.vm.cleanup();
        Ok(out)
    }

    // ---- download -------------------------------------------------------

    fn download(&mut self) -> Result<(), String> {
        let cache_dir = self.settings.cache_dir.join("distfiles");
        fs::create_dir_all(&cache_dir).map_err(|e| format!("{}: {e}", cache_dir.display()))?;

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

        for u in sources {
            let u = self.expand(&u);
            let (url, fname) = match u.split_once(" -> ") {
                Some((url, f)) => (url.trim().to_string(), f.trim().to_string()),
                None => {
                    let base = u.rsplit('/').next().unwrap_or(&u);
                    let base = base.split(['?', '#']).next().unwrap_or(base);
                    (u.clone(), base.to_string())
                }
            };
            if fname.is_empty() || fname.contains('/') {
                return Err(format!("{u}: can't tell the file name (use `URL -> name`)"));
            }
            let tgt = cache_dir.join(&fname);
            self.fetch_source(&url, &fname, &tgt)?;
            self.verify_source(&fname, &tgt)?;

            // into the work directory, then extract
            let work_tgt = self.host(&self.workdir).join(&fname);
            util::clone_file(&tgt, &work_tgt)
                .map_err(|e| format!("{}: {e}", work_tgt.display()))?;
            let cmd: Option<Vec<&str>> = if glob_match("*.zip", &fname) {
                Some(vec!["unzip", "-q", &fname])
            } else if ["*.tar.*", "*.tgz", "*.tbz2", "*.tbz", "*.txz", "*.tar"]
                .iter()
                .any(|p| glob_match(p, &fname))
            {
                Some(vec!["tar", "xf", &fname])
            } else if glob_match("*.gz", &fname) {
                Some(vec!["gunzip", &fname])
            } else if glob_match("*.xz", &fname) {
                Some(vec!["xz", "-d", &fname])
            } else {
                None
            };
            if let Some(cmd) = cmd {
                info!("extracting {fname}...");
                let argv: Vec<String> = cmd.iter().map(|s| (*s).to_string()).collect();
                if let Err(e) = self.run_in(&self.workdir.clone(), &argv) {
                    info!("Failed: {e}");
                }
                if self.src.is_empty() {
                    self.detect_src();
                }
            }
        }
        if self.src.is_empty() {
            // nothing extracted to a directory: build in the work directory
            self.src.clone_from(&self.workdir);
            self.vars.insert("S".into(), self.src.clone());
        }
        Ok(())
    }

    fn detect_src(&mut self) {
        let work = self.host(&self.workdir);
        let mut dirs: Vec<String> = fs::read_dir(&work)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        dirs.sort();
        if let Some(d) = dirs.first() {
            self.src = format!("{}/{d}", self.workdir);
            self.vars.insert("S".into(), self.src.clone());
        }
    }

    fn fetch_source(&self, url: &str, fname: &str, tgt: &Path) -> Result<(), String> {
        if tgt.exists() {
            return Ok(());
        }
        if self.settings.offline {
            return Err(format!("{fname} is not downloaded and --offline was given"));
        }
        let (cat, name) = (self.pkg.category(), self.pkg.name());
        let cache_url = format!(
            "https://pkg.azusa.jp/src/main/{cat}/{name}/{}",
            fname.replace('+', "%2B")
        );
        if fetch::download(&cache_url, tgt).is_ok() {
            return Ok(());
        }
        fetch::download(url, tgt)?;
        // mirror the file to the source cache, when we can
        if which("aws") {
            let st = std::process::Command::new("aws")
                .args(["s3", "cp"])
                .arg(tgt)
                .arg(format!("s3://azusa-pkg/src/main/{cat}/{name}/{fname}"))
                .status();
            if !st.is_ok_and(|s| s.success()) {
                info!("Warning: failed to upload {fname} to the S3 cache");
            }
        }
        Ok(())
    }

    /// Check `tgt` against `metadata.toml`, recording what's new.
    fn verify_source(&mut self, fname: &str, tgt: &Path) -> Result<(), String> {
        info!("Checking {fname}");
        let size = fs::metadata(tgt).map_err(|e| e.to_string())?.len();
        let hashes = fetch::hash_file(tgt).map_err(|e| format!("failed to compute hash: {e}"))?;
        let mut updated = false;
        let info = self.meta.files.entry(fname.to_string()).or_insert_with(|| {
            updated = true;
            FileInfo {
                size,
                added: Some(util::rfc3339_now()),
                hashes: Default::default(),
            }
        });
        if info.size != size {
            return Err(format!(
                "invalid file size for {fname}: {size}, expected {} (delete {} to download it again)",
                info.size,
                tgt.display()
            ));
        }
        if info.added.is_none() {
            info.added = Some(util::rfc3339_now());
            updated = true;
        }
        for (name, value) in hashes {
            match info.hashes.get(name) {
                Some(good) if *good != value => {
                    return Err(format!("failed checking {fname}: {name} hash value fail"));
                }
                Some(_) => {}
                None => {
                    info.hashes.insert(name.to_string(), value);
                    updated = true;
                }
            }
        }
        if updated {
            self.pkg
                .save_metadata(&self.meta)
                .map_err(|e| format!("saving metadata: {e}"))?;
        }
        Ok(())
    }

    // ---- patches & imports ---------------------------------------------

    fn apply_patches(&self) -> Result<(), String> {
        for patch in &self.i.patches {
            let host = self.pkg.dir.join("files").join(patch);
            if !host.is_file() {
                return Err(format!("missing patch file: {}", host.display()));
            }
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

    fn do_import(&mut self) -> Result<(), String> {
        let mut pkgconfig = Vec::new();
        let mut candidates = Vec::new(); // (include dir, lib dir)
        for s in &self.i.import {
            if !s.contains('/') {
                pkgconfig.push(s.clone());
                continue;
            }
            let (name, vers) = match s.split_once(':') {
                Some((n, v)) => (n, format!(".{v}")),
                None => (s.as_str(), String::new()),
            };
            let vers = format!("{vers}.{}.{}", self.os, self.arch);
            let name = name.replace('/', ".");
            candidates.push((
                format!("/pkg/main/{name}.dev{vers}/include"),
                format!("/pkg/main/{name}.libs{vers}/lib{}", self.libsuffix),
            ));
        }

        if !candidates.is_empty() {
            // which of these exist, asked in one go
            let dirs: Vec<String> = candidates
                .iter()
                .flat_map(|(a, b)| [util::shell_quote(a), util::shell_quote(b)])
                .collect();
            let out = self.capture(
                "/",
                &format!(
                    "for d in {}; do [ -d \"$d\" ] && echo \"$d\"; done; true",
                    dirs.join(" ")
                ),
            )?;
            let found: Vec<&str> = out.lines().collect();
            for (inc, lib) in candidates {
                if found.contains(&inc.as_str()) {
                    self.append_var("CPPFLAGS", &format!("-I{inc}"), " ");
                    self.append_var("CPATH", &inc, ":");
                    self.append_var("CMAKE_SYSTEM_INCLUDE_PATH", &inc, ";");
                }
                if found.contains(&lib.as_str()) {
                    self.append_var("LDFLAGS", &format!("-L{lib}"), " ");
                    self.append_var("CMAKE_SYSTEM_LIBRARY_PATH", &lib, ";");
                }
            }
        }

        if !pkgconfig.is_empty() {
            let names = pkgconfig
                .iter()
                .map(|s| util::shell_quote(s))
                .collect::<Vec<_>>()
                .join(" ");
            let mut argv = vec![
                "pkg-config".to_string(),
                "--exists".into(),
                "--print-errors".into(),
            ];
            argv.extend(pkgconfig.iter().cloned());
            self.run_in("/", &argv)?;
            let inc = self.capture("/", &format!("pkg-config --cflags-only-I {names}"))?;
            let inc = inc.trim().to_string();
            if !inc.is_empty() {
                self.append_var("CPPFLAGS", &inc, " ");
            }
            for v in inc.split_whitespace() {
                let p = v.trim_start_matches("-I").to_string();
                self.append_var("CPATH", &p, ":");
                self.append_var("CMAKE_SYSTEM_INCLUDE_PATH", &p, ";");
            }
            let lib = self.capture("/", &format!("pkg-config --libs-only-L {names}"))?;
            let lib = lib.trim().to_string();
            if !lib.is_empty() {
                self.append_var("LDFLAGS", &lib, " ");
            }
            for v in lib.split_whitespace() {
                let p = v.trim_start_matches("-L").to_string();
                self.append_var("CMAKE_SYSTEM_LIBRARY_PATH", &p, ";");
            }
        }
        Ok(())
    }

    // ---- engines --------------------------------------------------------

    fn expanded_arguments(&self) -> Vec<String> {
        self.i.arguments.iter().map(|a| self.expand(a)).collect()
    }

    fn jobs(&self) -> String {
        format!("-j{}", self.vm.ncpus())
    }

    fn build_autoconf(&mut self) -> Result<(), String> {
        let i = self.i.clone();
        // up to date config.sub & config.guess
        let work = self.host(&self.workdir);
        let flist = util::find_files(&work, &["config.sub", "config.guess"]);
        if !flist.is_empty() {
            let mut script = String::from("set -e\n");
            for f in &flist {
                info!("upgrading {}", f.display());
                let base = f.file_name().unwrap().to_string_lossy();
                script.push_str(&format!(
                    "cp -f /pkg/main/sys-devel.gnuconfig.core/share/gnuconfig/{base} {}\n",
                    util::shell_quote(&format!("{}/{}", self.workdir, f.display()))
                ));
            }
            self.sh_in("/", &script)?;
        }

        self.run_many_in(&self.src, &i.configure_pre)?;

        if i.has_option("autoreconf") {
            info!("Running autoreconf tools...");
            self.run_in(
                &self.src,
                &["libtoolize".into(), "--force".into(), "--install".into()],
            )?;
            let mut reconf: Vec<String> = [
                "autoreconf",
                "-fi",
                "-I",
                "/pkg/main/azusa.symlinks.core/share/aclocal/",
            ]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
            if self.host(&self.src).join("m4").is_dir() {
                reconf.extend(["-I".to_string(), format!("{}/m4", self.src)]);
            }
            self.run_in(&self.src, &reconf)?;
        }

        let cnf = self.find_configure().ok_or("could not find configure")?;
        let mut args = vec![cnf.clone(), format!("--prefix={}", self.dir("core"))];
        if !i.has_option("light") {
            args.extend([
                "--sysconfdir=/etc".to_string(),
                format!("--host={}", self.chost),
                format!("--build={}", self.chost),
                format!("--includedir={}/include", self.dir("dev")),
                format!("--libdir={}/lib{}", self.dir("libs"), self.libsuffix),
                format!("--datarootdir={}/share", self.dir("core")),
                format!("--mandir={}/man", self.dir("doc")),
            ]);
            if !i.has_option("213") {
                args.push(format!("--docdir={}/doc", self.dir("doc")));
            }
        }
        args.extend(self.expanded_arguments());

        let cnf_dir = cnf.rsplit_once('/').map_or("/", |p| p.0).to_string();
        let build_dir = if i.has_option("build_in_tree") {
            cnf_dir.clone()
        } else {
            self.temp.clone()
        };

        self.run_in(&build_dir, &args)?;
        self.run_many_in(&cnf_dir, &i.configure_post)?;
        self.run_many_in(&build_dir, &i.compile_pre)?;
        self.run_in(&build_dir, &["make".into(), self.jobs()])?;
        self.run_many_in(&build_dir, &i.compile_post)?;
        self.run_many_in(&build_dir, &i.install_pre)?;
        self.run_in(
            &build_dir,
            &[
                "make".into(),
                "install".into(),
                format!("DESTDIR={}", self.dist),
                "LDCONFIG=/bin/true".into(),
            ],
        )?;
        self.run_many_in(&build_dir, &i.install_post)
    }

    fn find_configure(&self) -> Option<String> {
        use std::os::unix::fs::PermissionsExt;
        if self.src.is_empty() {
            return None;
        }
        let t = format!("{}/configure", self.src);
        let md = fs::metadata(self.host(&t)).ok()?;
        (md.permissions().mode() & 0o111 != 0).then_some(t)
    }

    fn build_cmake(&mut self) -> Result<(), String> {
        let i = self.i.clone();
        let rules = format!("{}/azusa_rules.cmake", self.base);
        let cpp = self.var("CPPFLAGS").to_string();
        let fc = self.var("FCFLAGS").to_string();
        let rules_text = format!(
            "set(CMAKE_ASM_COMPILE_OBJECT \"<CMAKE_ASM_COMPILER> <DEFINES> <INCLUDES> {cpp} <FLAGS> -o <OBJECT> -c <SOURCE>\" CACHE STRING \"ASM compile command\" FORCE)\n\
set(CMAKE_ASM-ATT_COMPILE_OBJECT \"<CMAKE_ASM-ATT_COMPILER> <DEFINES> <INCLUDES> {cpp} <FLAGS> -o <OBJECT> -c -x assembler <SOURCE>\" CACHE STRING \"ASM-ATT compile command\" FORCE)\n\
set(CMAKE_ASM-ATT_LINK_FLAGS \"-nostdlib\" CACHE STRING \"ASM-ATT link flags\" FORCE)\n\
set(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> <DEFINES> <INCLUDES> {cpp} <FLAGS> -o <OBJECT> -c <SOURCE>\" CACHE STRING \"C compile command\" FORCE)\n\
set(CMAKE_CXX_COMPILE_OBJECT \"<CMAKE_CXX_COMPILER> <DEFINES> <INCLUDES> {cpp} <FLAGS> -o <OBJECT> -c <SOURCE>\" CACHE STRING \"C++ compile command\" FORCE)\n\
set(CMAKE_Fortran_COMPILE_OBJECT \"<CMAKE_Fortran_COMPILER> <DEFINES> <INCLUDES> {fc} <FLAGS> -o <OBJECT> -c <SOURCE>\" CACHE STRING \"Fortran compile command\" FORCE)\n"
        );
        fs::write(self.host(&rules), rules_text).map_err(|e| e.to_string())?;

        let common = format!("{}/azusa_common_config.cmake", self.base);
        let (core, libs, doc, sfx) = (
            self.dir("core"),
            self.dir("libs"),
            self.dir("doc"),
            &self.libsuffix,
        );
        let common_text = format!(
            "set(LIB_SUFFIX \"{sfx}\" CACHE STRING \"library path suffix\" FORCE)\n\
set(CMAKE_INSTALL_BINDIR \"{core}/bin\" CACHE PATH \"\")\n\
set(CMAKE_INSTALL_DATADIR \"{core}/share\" CACHE PATH \"\")\n\
set(CMAKE_INSTALL_LIBDIR \"{libs}/lib{sfx}\" CACHE PATH \"Output directory for libraries\")\n\
set(CMAKE_INSTALL_DOCDIR \"{doc}\" CACHE PATH \"\")\n\
set(CMAKE_INSTALL_INFODIR \"{doc}/info\" CACHE PATH \"\")\n\
set(CMAKE_INSTALL_MANDIR \"{doc}/man\" CACHE PATH \"\")\n\
set(CMAKE_USER_MAKE_RULES_OVERRIDE \"{rules}\" CACHE FILEPATH \"Azusa override rules\")\n\
set(BUILD_SHARED_LIBS ON CACHE BOOL \"\")\n"
        );
        fs::write(self.host(&common), common_text).map_err(|e| e.to_string())?;

        // for kde's extra-cmake-modules
        self.vars.insert(
            "ECM_DIR".into(),
            "/pkg/main/kde-frameworks.extra-cmake-modules.core/share/ECM/cmake".into(),
        );
        let root = match self.var("CMAKE_ROOT") {
            "" => self.src.clone(),
            v => v.to_string(),
        };
        let mut args = vec![
            "cmake".to_string(),
            root,
            "-C".into(),
            common,
            "-G".into(),
            "Ninja".into(),
            "-Wno-dev".into(),
            format!("-DCMAKE_INSTALL_PREFIX={core}"),
            "-DCMAKE_BUILD_TYPE=Release".into(),
            "-DBUILD_SHARED_LIBS=ON".into(),
            format!(
                "-DCMAKE_SYSTEM_INCLUDE_PATH={}",
                self.var("CMAKE_SYSTEM_INCLUDE_PATH")
            ),
            format!(
                "-DCMAKE_SYSTEM_LIBRARY_PATH={}",
                self.var("CMAKE_SYSTEM_LIBRARY_PATH")
            ),
            format!("-DCMAKE_C_FLAGS={cpp}"),
            format!("-DCMAKE_CXX_FLAGS={cpp}"),
        ];
        args.extend(self.expanded_arguments());
        self.ninja_build(&i, &args)
    }

    fn build_meson(&mut self) -> Result<(), String> {
        let i = self.i.clone();
        let root = match self.var("MESON_ROOT") {
            "" => self.src.clone(),
            v => v.to_string(),
        };
        let mut args = vec![
            "meson".to_string(),
            "setup".into(),
            root,
            format!("--prefix={}", self.dir("core")),
            format!("--libdir={}/lib{}", self.dir("libs"), self.libsuffix),
            format!("--includedir={}/include", self.dir("dev")),
            format!("--mandir={}/man", self.dir("doc")),
            "-Dbuildtype=release".into(),
        ];
        args.extend(self.expanded_arguments());
        self.ninja_build(&i, &args)
    }

    /// Configure with `configure`, then ninja and ninja install, with hooks.
    fn ninja_build(&mut self, i: &Instructions, configure: &[String]) -> Result<(), String> {
        let build_dir = self.temp.clone();
        self.run_many_in(&build_dir, &i.configure_pre)?;
        self.run_in(&build_dir, configure)?;
        self.run_many_in(&build_dir, &i.configure_post)?;
        self.run_many_in(&build_dir, &i.compile_pre)?;
        self.run_in(&build_dir, &["ninja".into(), self.jobs()])?;
        self.run_many_in(&build_dir, &i.compile_post)?;
        // DESTDIR for ninja install
        self.vars.insert("DESTDIR".into(), self.dist.clone());
        self.run_many_in(&build_dir, &i.install_pre)?;
        self.run_in(&build_dir, &["ninja".into(), "install".into()])?;
        self.run_many_in(&build_dir, &i.install_post)
    }

    fn build_none(&mut self) -> Result<(), String> {
        let i = self.i.clone();
        let d = self.src.clone();
        for hooks in [
            &i.configure_pre,
            &i.configure_post,
            &i.compile_pre,
            &i.compile_post,
            &i.install_pre,
            &i.install_post,
        ] {
            self.run_many_in(&d, hooks)?;
        }
        Ok(())
    }
}

/// `prog` is in the host's PATH.
pub fn which(prog: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(prog).is_file()))
}
