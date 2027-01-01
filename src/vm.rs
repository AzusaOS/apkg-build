//! The build sandbox: an AzusaOS userland run by nixvm.
//!
//! Each command runs in a fresh nixvm sandbox over the same state, so a
//! build's commands see each other's results:
//!
//! * `/` is a writable root kept in the build's [`Image`], initialized by
//!   AzusaOS's `makeroot.sh` on the first command (see [`nixvm::azusa`]);
//! * `/pkg/main` is the signed package tree (fetched on demand and cached in
//!   `~/.nixvm/apkg`) under a writable overlay, its changes in the image too,
//!   as the bubblewrap sandbox of `common/env.sh` sets it up — `archive_load`
//!   mounts a read-only snapshot of each built archive over it;
//! * more of the image is mounted where the build expects it (the build
//!   directory at `/build`, the package output at `/tmp/apkg`), and host
//!   directories read-only or as scratch (the recipes).
//!
//! What the guest writes stays in the image: nothing of it reaches the
//! host's filesystem, but the packages copied out of it afterwards. Host
//! directories are shown as root's (see [`OwnerMap`]).

use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use nixvm::Arch;
use nixvm::azusa::{self, Azusa};
use nixvm::fs::{FsToolMount, MountFs, Overlay, Passthrough, Shared, TmpFs};
use nixvm::oci::Platform;
use nixvm::sandbox::{Capture, Network, Sandbox, SandboxBuilder};

use crate::bootstrap::DistroRoot;
use crate::image::Image;
use crate::info;
use crate::ownmap::OwnerMap;
use crate::util::shell_quote;

/// The image's directory holding the guest root's changes.
pub const IMAGE_ROOT: &str = "/root";
/// The image's directory holding `/pkg/main`'s changes.
pub const IMAGE_PKG_MAIN: &str = "/pkg-main";

/// A directory of the build's image mounted in the guest.
#[derive(Debug, Clone)]
pub struct ImageMount {
    /// The image's directory.
    pub dir: String,
    pub guest: String,
}

/// Where a command's stdout goes.
pub enum Output<'a> {
    /// The host's stdout.
    Inherit,
    /// Collected.
    Capture(&'a mut String),
}

/// What the guest's root is made of.
#[derive(Debug)]
pub enum Root {
    /// AzusaOS: `makeroot.sh` over the package tree apkg serves.
    Azusa(Azusa),
    /// A fresh root built entirely from local package images.
    Unsigned {
        cpu: Arch,
        unsigned: Vec<(String, PathBuf)>,
    },
    /// A distribution's root with the build tools installed (bootstrap
    /// mode, see [`crate::bootstrap`]); `/pkg/main` holds only `unsigned`
    /// (`(name, squashfs file)`), mounted read-only.
    Distro {
        root: DistroRoot,
        tools: Image,
        unsigned: Vec<(String, PathBuf)>,
    },
}

/// The sandbox a package is built in.
#[derive(Debug)]
pub struct Vm {
    root: Root,
    platform: &'static str,
    state: PathBuf,
    loaded: Vec<(String, PathBuf)>,
    image: Image,
    image_mounts: Vec<ImageMount>,
    recipes: Shared<Overlay>,
    ncpus: usize,
    mem_bytes: Option<u64>,
    offline: bool,
}

/// Target ABI and the guest providing the initial build tools. A bootstrap
/// target does not need to exist in the Azusa package index.
#[derive(Debug, Clone, Copy)]
pub struct Target {
    pub name: &'static str,
    pub platform: &'static str,
    pub cpu: Arch,
    pub chost: &'static str,
    pub bits: u32,
    pub libsuffix: &'static str,
    pub kernel_arch: &'static str,
    pub loader: &'static str,
    pub(crate) gcc_options: &'static [&'static str],
    pub(crate) aliases: &'static [&'static str],
    pub(crate) distro: Platform,
    pub(crate) bootstrap_only: bool,
    pub(crate) personality: Option<&'static str>,
}

/// Match the OS and CPU components of a package stem (without `.squashfs`).
pub(crate) fn package_matches(name: &str, platform: &str) -> bool {
    let Some((os, arch)) = platform.split_once('.') else {
        return false;
    };
    let mut parts = name.rsplit('.');
    parts.next().is_some_and(|a| a == arch || a == "any")
        && parts.next().is_some_and(|o| o == os || o == "any")
        && parts.next().is_some_and(|p| !p.is_empty())
}

impl Target {
    pub(crate) fn cross_cpu(self) -> bool {
        Some(self.cpu) != Arch::host_native()
    }
}

pub(crate) const TARGETS: &[Target] = &[
    Target {
        name: "amd64",
        gcc_options: &[],
        aliases: &["x86_64"],
        platform: "linux.amd64",
        cpu: Arch::X86_64,
        distro: Platform::Amd64,
        chost: "x86_64-pc-linux-gnu",
        bits: 64,
        libsuffix: "64",
        kernel_arch: "x86",
        loader: "ld-linux-x86-64.so.2",
        bootstrap_only: false,
        personality: None,
    },
    Target {
        name: "arm64",
        gcc_options: &[],
        aliases: &["aarch64"],
        platform: "linux.arm64",
        cpu: Arch::Aarch64,
        distro: Platform::Arm64,
        chost: "aarch64-unknown-linux-gnu",
        bits: 64,
        libsuffix: "",
        kernel_arch: "arm64",
        loader: "ld-linux-aarch64.so.1",
        bootstrap_only: false,
        personality: None,
    },
    Target {
        name: "386",
        gcc_options: &["--with-arch=i686"],
        aliases: &["x86", "i386", "i686"],
        platform: "linux.386",
        cpu: Arch::X86_64,
        // nixvm runs i386 executables but its OCI puller requires an
        // amd64 base. Stage 1 uses that base's multilib compiler.
        distro: Platform::Amd64,
        chost: "i686-pc-linux-gnu",
        bits: 32,
        libsuffix: "",
        kernel_arch: "x86",
        loader: "ld-linux.so.2",
        bootstrap_only: false,
        personality: Some("i686"),
    },
    Target {
        name: "arm",
        gcc_options: &[
            "--with-arch=armv7-a",
            "--with-fpu=vfpv3-d16",
            "--with-float=hard",
        ],
        aliases: &["armhf", "armv7", "armv7l", "armv8l"],
        platform: "linux.arm",
        cpu: Arch::Aarch64,
        distro: Platform::ArmV7,
        chost: "armv7a-unknown-linux-gnueabihf",
        bits: 32,
        libsuffix: "",
        kernel_arch: "arm",
        loader: "ld-linux-armhf.so.3",
        bootstrap_only: true,
        personality: Some("linux32"),
    },
    Target {
        name: "armv6",
        gcc_options: &["--with-arch=armv6", "--with-float=soft"],
        aliases: &["armv6l"],
        platform: "linux.armv6",
        cpu: Arch::Aarch64,
        distro: Platform::ArmV6,
        chost: "armv6-unknown-linux-gnueabi",
        bits: 32,
        libsuffix: "",
        kernel_arch: "arm",
        loader: "ld-linux.so.3",
        bootstrap_only: true,
        personality: Some("linux32"),
    },
];

fn platform_target(platform: &str) -> Option<&'static Target> {
    TARGETS.iter().find(|t| t.platform == platform)
}

/// Normalize a target or Rust host architecture name to the Azusa spelling.
pub fn canonical_arch(name: &str) -> Result<&'static str, String> {
    Ok(arch_of(name)?.name)
}

/// Look up a target by its package name or an alias.
pub fn arch_of(name: &str) -> Result<Target, String> {
    TARGETS
        .iter()
        .copied()
        .find(|t| t.name == name || t.aliases.contains(&name))
        .ok_or_else(|| format!("unsupported arch: {name}"))
}

/// The host's architecture, as Azusa names it.
pub fn host_arch() -> &'static str {
    canonical_arch(std::env::consts::ARCH).unwrap_or("amd64")
}

// A host daemon may fetch packages on demand, even when the guest has no
// network. Offline builds must use the local package cache exclusively.
fn host_packages(offline: bool, setting: Option<&str>) -> azusa::HostPkg {
    use azusa::HostPkg;
    if offline {
        return HostPkg::Off;
    }
    match setting.map(str::to_ascii_lowercase).as_deref() {
        Some("0" | "no" | "false" | "off") => HostPkg::Off,
        Some("1" | "yes" | "true" | "on") => HostPkg::On,
        _ => HostPkg::from_env(),
    }
}

/// [`open_db`], also serving the unsigned `<name>.<os>.<arch>.squashfs`
/// images in directory `unsigned` as packages (over the repository's: see
/// apkg's `Config::unsigned`).
pub fn open_db_with(
    target: Target,
    offline: bool,
    unsigned: Option<&Path>,
) -> Result<Azusa, String> {
    use azusa::apkg;
    apkg::set_quiet(std::env::var_os("APKG_BUILD_APKG_LOG").is_none());
    let err = |e: apkg::Error| format!("failed to open the AzusaOS package database: {e}");
    // nixvm as a library does not read process NIXVM_* settings by default.
    // Honor package settings without changing the process-wide VM defaults.
    let cache = std::env::var_os("NIXVM_CACHE")
        .filter(|dir| !dir.is_empty())
        .map_or_else(azusa::default_cache_dir, |dir| {
            PathBuf::from(dir).join("apkg")
        });
    if unsigned.is_none() && target.platform == azusa::platform(target.cpu) {
        let opts = azusa::OpenOptions {
            arch: target.cpu,
            offline,
            host_pkg: host_packages(offline, std::env::var("NIXVM_HOST_PKG").ok().as_deref()),
            ..azusa::OpenOptions::default()
        };
        return azusa::open_with(&cache, &opts).map_err(err);
    }
    // A platform nixvm has no guest of its own for, or unsigned packages
    // (which nixvm's options don't take, nor the host's /pkg/main has):
    // the index opened as open_with does, run on `target.cpu`.
    let mut cfg = apkg::Config::new(azusa::DATABASE, cache);
    cfg.archos = apkg::ArchOs::parse(target.platform)
        .ok_or_else(|| format!("{} has no Azusa platform, use bootstrap", target.name))?;
    cfg.offline = offline;
    cfg.unsigned = unsigned.map(Path::to_path_buf);
    let db = apkg::Db::open(cfg).map_err(err)?;
    if let Some(dir) = unsigned {
        // apkg skips unreadable images. A build explicitly requesting one
        // must fail instead of silently using a package from the index.
        let loaded: std::collections::HashSet<_> = db.list_unsigned().into_iter().collect();
        let suffix = format!(".{}", target.platform);
        let err = |e| format!("reading {}: {e}", dir.display());
        for entry in std::fs::read_dir(dir).map_err(err)? {
            let path = entry.map_err(err)?.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".squashfs") else {
                continue;
            };
            if !package_matches(stem, target.platform) {
                continue;
            }
            // list_unsigned only includes the primary platform. Check the
            // fully-qualified name for images such as linux.any and any.any.
            let present = if stem.ends_with(&suffix) {
                loaded.contains(stem)
            } else {
                db.find(stem)
                    .is_ok_and(|p| p.is_unsigned() && p.name() == stem)
            };
            if !present {
                return Err(format!(
                    "could not load unsigned package {}",
                    path.display()
                ));
            }
        }
    }
    let stale = db
        .last_checked()
        .is_none_or(|t| t.elapsed().is_ok_and(|age| age > azusa::UPDATE_AFTER));
    if !offline && stale {
        // Unreachable is fine: the local index stays in use.
        let _ = db.update();
    }
    Ok(Azusa::from_db_for(db, target.cpu))
}

impl Vm {
    /// A sandbox whose root and `/pkg/main` changes live in `image`, which
    /// also serves `image_mounts`; host state (made if missing) in `state`.
    /// Both go at [`Vm::cleanup`].
    pub fn new(
        root: Root,
        platform: &'static str,
        state: &Path,
        image: Image,
        image_mounts: Vec<ImageMount>,
        repo: &Path,
    ) -> Result<Self, String> {
        let err = |e: std::io::Error| format!("{}: {e}", image.path().display());
        std::fs::create_dir_all(state).map_err(|e| format!("{}: {e}", state.display()))?;
        for dir in [IMAGE_ROOT, IMAGE_PKG_MAIN]
            .into_iter()
            .chain(image_mounts.iter().map(|m| m.dir.as_str()))
        {
            image.mkdir_all(dir, 0o755).map_err(err)?;
        }
        // common/init.sh's envcheck wants proof of a sandboxed /pkg/main.
        image
            .mkdir_all(&format!("{IMAGE_ROOT}/.pkg-main-rw"), 0o755)
            .map_err(err)?;
        let md = std::fs::metadata(state).map_err(|e| e.to_string())?;
        if let Root::Distro { unsigned, .. } | Root::Unsigned { unsigned, .. } = &root {
            // Make the mount points before linking any version prefixes.
            for (name, _) in unsigned {
                image
                    .mkdir_all(&format!("{IMAGE_PKG_MAIN}/{name}"), 0o755)
                    .map_err(err)?;
            }
            crate::bootstrap::link_packages(
                &image,
                IMAGE_PKG_MAIN,
                unsigned.iter().map(|(name, _)| name.as_str()),
            )?;
        }
        if let Root::Unsigned { unsigned, .. } = &root {
            crate::unsigned::assemble(&image, unsigned, platform_target(platform))?;
        }
        // The sandbox is recreated per command. Share the whole overlay
        // (including whiteouts) for exactly one build.
        let lower = OwnerMap::new(Passthrough::read_only(repo), md.uid(), md.gid());
        let mut upper = TmpFs::new();
        if let Some(target) = platform_target(platform)
            && target.distro.is_arm32()
        {
            arm_recipe_overlay(repo, &mut upper, target)
                .map_err(|e| format!("preparing common/arch.sh for arm: {e}"))?;
        }
        let recipes = Shared::new(Overlay::new(Box::new(lower), Box::new(upper)));
        Ok(Self {
            root,
            platform,
            state: state.to_path_buf(),
            loaded: Vec::new(),
            image,
            image_mounts,
            recipes,
            ncpus: std::thread::available_parallelism().map_or(1, usize::from),
            mem_bytes: None,
            offline: false,
        })
    }

    pub fn ncpus(&self) -> usize {
        self.ncpus
    }

    pub fn set_ncpus(&mut self, n: usize) {
        self.ncpus = n.max(1);
    }

    pub fn set_mem_bytes(&mut self, bytes: u64) {
        self.mem_bytes = Some(bytes);
    }

    /// Restrict all guest commands, including interactive shells, to loopback.
    pub fn set_offline(&mut self, offline: bool) {
        self.offline = offline;
    }

    /// The build's disk.
    pub fn image(&self) -> &Image {
        &self.image
    }

    /// The image's path of guest path `p`, when an image mount has it.
    pub fn image_path(&self, p: &str) -> Option<String> {
        self.image_mounts.iter().find_map(|m| {
            let rest = p.strip_prefix(m.guest.as_str())?;
            (rest.is_empty() || rest.starts_with('/')).then(|| format!("{}{rest}", m.dir))
        })
    }

    /// Mount the actual compressed packages, preserving inode identity and
    /// metadata even as post_load modifies the separate staging tree.
    pub(crate) fn register_archives(&mut self, archives: &[String]) -> Result<(), String> {
        for archive in archives {
            let file = archive.rsplit('/').next().unwrap();
            let name = file
                .strip_suffix(".squashfs")
                .ok_or_else(|| format!("bad archive name {file}"))?;
            info!("Loading {name} into /pkg/main");
            let path = self.state.join(file);
            self.image
                .copy_out(archive, &path)
                .map_err(|e| format!("loading {file}: {e}"))?;
            crate::export::check_archive(&path)?;
            let point = format!("{IMAGE_PKG_MAIN}/{name}");
            self.image
                .remove_all(&point)
                .and_then(|()| self.image.mkdir_all(&point, 0o755))
                .map_err(|e| format!("{point}: {e}"))?;
            self.loaded.push((name.to_owned(), path));
        }
        if let Root::Distro { unsigned, .. } | Root::Unsigned { unsigned, .. } = &mut self.root {
            unsigned.retain(|(name, _)| !self.loaded.iter().any(|(loaded, _)| name == loaded));
        }
        crate::bootstrap::link_packages(
            &self.image,
            IMAGE_PKG_MAIN,
            self.loaded.iter().map(|(name, _)| name.as_str()),
        )
    }

    /// Remove the sandbox's state, and its image unless `keep`.
    pub fn cleanup(&self, keep: bool) {
        let _ = crate::util::remove_all(&self.state);
        if keep {
            let _ = self.image.flush();
            info!("Build image kept: {}", self.image.path().display());
        } else {
            let _ = std::fs::remove_file(self.image.path());
        }
    }

    fn builder(&self, cwd: &str, argv: Vec<String>) -> Result<SandboxBuilder, String> {
        let upper = self.image.mount(IMAGE_ROOT);
        let pkg_main = self.image.mount(IMAGE_PKG_MAIN);
        let mut b = Sandbox::builder()
            .no_work_dir()
            .ncpus(self.ncpus)
            .network(if self.offline {
                Network::None
            } else {
                Network::Host
            });
        match &self.root {
            Root::Azusa(az) => {
                let az = az.clone();
                let bare = az.clone();
                b = b
                    .arch(az.arch())
                    .mount("/", move || {
                        let mut fs = with_mount_points(Box::new(Overlay::new(
                            Box::new(TmpFs::new()),
                            Box::new(upper.clone()),
                        )));
                        if fs.stat(PKG_MAIN_RO_DIR).is_none() {
                            let _ = fs.mkdir(PKG_MAIN_RO_DIR, 0o755);
                        }
                        fs
                    })
                    .mount(azusa::PKG_MAIN, move || {
                        Box::new(Overlay::new(az.pkg_fs(), Box::new(pkg_main.clone())))
                            as Box<dyn MountFs>
                    })
                    // The overlay above doesn't pass apkg's ioctls through
                    // (apkg-ctl provides, ls…): the bare tree is also at
                    // /pkg/.main-ro, Azusa's read-only fallback.
                    .mount(PKG_MAIN_RO, move || bare.pkg_fs());
            }
            Root::Unsigned { cpu, .. } => {
                b = b
                    .arch(*cpu)
                    .env("LD_LIBRARY_PATH=/lib64:/lib")
                    .mount("/", move || with_mount_points(Box::new(upper.clone())));
            }
            Root::Distro { root, tools, .. } => {
                let lower = squashfs_mount(&root.lower)?;
                let tools = tools.mount("/");
                b = b.arch(root.cpu).mount("/", move || {
                    let base = Overlay::new(lower(), Box::new(tools.clone()));
                    with_mount_points(Box::new(Overlay::new(
                        Box::new(base),
                        Box::new(upper.clone()),
                    )))
                });
            }
        }
        if let Root::Distro { unsigned, .. } | Root::Unsigned { unsigned, .. } = &self.root {
            let pkg_main = self.image.mount(IMAGE_PKG_MAIN);
            b = b.mount(azusa::PKG_MAIN, move || {
                Box::new(pkg_main.clone()) as Box<dyn MountFs>
            });
            for (name, file) in unsigned {
                b = b.mount(format!("{}/{name}", azusa::PKG_MAIN), squashfs_mount(file)?);
            }
        }
        for (name, file) in &self.loaded {
            b = b.mount(format!("{}/{name}", azusa::PKG_MAIN), squashfs_mount(file)?);
        }
        for m in &self.image_mounts {
            let fs = self.image.mount(&m.dir);
            b = b.mount(m.guest.clone(), move || -> Box<dyn MountFs> {
                Box::new(fs.clone())
            });
        }
        let recipes = self.recipes.clone();
        b = b.mount(crate::build::GUEST_RECIPES, move || {
            Box::new(recipes.clone()) as Box<dyn MountFs>
        });
        if let Some(m) = self.mem_bytes {
            b = b.mem_bytes(m);
        }
        Ok(b.cwd(cwd).command(self.pid1(argv)))
    }

    /// PID 1's argv: nixvm's, for a root of `self.platform`'s packages.
    fn pid1(&self, mut argv: Vec<String>) -> Vec<String> {
        if let Some(personality) = platform_target(self.platform).and_then(|t| t.personality) {
            // Keep uname -m, config.guess and common/arch.sh on the 32-bit ABI.
            argv.splice(0..0, ["/usr/bin/setarch".to_string(), personality.into()]);
        }
        let Root::Azusa(az) = &self.root else {
            return argv;
        };
        let mut pid1 = az.pid1(argv);
        let native = azusa::platform(az.arch());
        if self.platform != native {
            // makeroot.sh (the amd64 one: see azusa::MAKEROOT_AMD64) with
            // the platform swapped, run by the platform's own busybox.
            pid1[0] = pid1[0].replace(native, self.platform);
            pid1[3] = pid1[3].replace(
                &format!("sh {}", azusa::MAKEROOT),
                &format!(
                    "sed s/{native}/{}/g {} >/tmp/.makeroot.sh && sh /tmp/.makeroot.sh",
                    self.platform,
                    azusa::MAKEROOT_AMD64.replace(".linux.amd64", &format!(".{native}"))
                ),
            );
            pid1[4] = pid1[4].replace(native, self.platform);
        }
        pid1
    }

    /// Run `argv` in `cwd` with exactly the environment `env` (`KEY=VALUE`).
    pub fn run(
        &self,
        cwd: &str,
        argv: &[String],
        env: &[String],
        out: Output<'_>,
    ) -> Result<(), String> {
        let mut full = vec!["/usr/bin/env".to_string(), "-i".to_string()];
        full.extend(env.iter().cloned());
        full.extend(argv.iter().cloned());
        let mut b = self.builder(cwd, full)?.stderr(std::io::stderr());
        let cap = Capture::new();
        b = match out {
            Output::Inherit => b.stdout(std::io::stdout()),
            Output::Capture(_) => b.stdout(cap.writer()),
        };
        let outcome = b.execute().map_err(|e| format!("sandbox: {e}"))?;
        static BACKEND: std::sync::Once = std::sync::Once::new();
        BACKEND.call_once(|| {
            info!("Guest CPU backend: {}", outcome.backend);
        });
        if let Output::Capture(s) = out {
            *s = cap.text();
        }
        let _ = std::io::stdout().flush();
        if outcome.success() {
            return Ok(());
        }
        for u in &outcome.unsupported {
            info!("sandbox: unsupported: {u:?}");
        }
        if let Some(l) = &outcome.limit {
            return Err(format!(
                "{} stopped by a sandbox limit: {l:?}",
                display_cmd(argv)
            ));
        }
        Err(format!(
            "{} failed with exit code {}",
            display_cmd(argv),
            outcome.exit_code
        ))
    }

    /// Run `argv` interactively on the host's terminal; returns its exit code.
    pub fn interactive(&self, cwd: &str, argv: Vec<String>, env: &[String]) -> Result<i32, String> {
        let mut b = self.builder(cwd, argv)?;
        for kv in env {
            b = b.env(kv.clone());
        }
        b.run().map_err(|e| format!("sandbox: {e}"))
    }
}

// Legacy common/init.sh sources common/arch.sh before any recipe hooks.
// Teach known helpers which ABI linux32 is running. Only the guest's
// scratch copy is changed.
fn arm_recipe_overlay(repo: &Path, upper: &mut TmpFs, target: &Target) -> std::io::Result<()> {
    const HELPER: &str = "common/arch.sh";
    let path = repo.join(HELPER);
    if !path.is_file() {
        return Ok(());
    }
    if let Some(script) = arm_arch_script(&std::fs::read_to_string(path)?, target) {
        upper.mkdir("common", 0o755)?;
        upper.create(HELPER, 0o755)?;
        if upper.write_at(HELPER, 0, script.as_bytes())? != script.len() {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
    }
    Ok(())
}

fn arm_arch_script(source: &str, target: &Target) -> Option<String> {
    const ARCH_DEFAULT: &str = "\t*)\n\t\techo \"Unsupported arch: $ARCH\"";
    const CHOST_DEFAULT: &str = "\t\t*)\n\t\t\techo \"Unsupported arch: $1\"";
    let (name, triple) = (target.name, target.chost);
    let pattern = if name == "armv6" {
        "armv6|armv6l|armv8l"
    } else {
        "arm|armv7l|armv8l"
    };
    // Recent helpers recognize linux32's armv8l but assume armv7 hard
    // float. Split that case only when we recognize the upstream mapping.
    if name == "armv6"
        && source.contains("\tarmv7*|armv8l)")
        && source.contains("\t\tarm|armv7*|armv8l)")
        && source.contains("CHOST=\"armv7a-unknown-linux-gnueabihf\"")
        && source.contains(ARCH_DEFAULT)
        && !source.contains("ARCH=armv6")
    {
        let text = source.replacen(
            "\tarmv7*|armv8l)",
            &format!(
                "\t{pattern}) ARCH={name}; BITS=32; LIB_SUFFIX=; CHOST={triple} ;;\n\tarmv7*)"
            ),
            1,
        );
        return Some(text.replacen(
            "\t\tarm|armv7*|armv8l)",
            &format!("\t\t{pattern}) echo {triple}; return ;;\n\t\tarm|armv7*)"),
            1,
        ));
    }
    if !source.contains(ARCH_DEFAULT)
        || source.contains("armv8l")
        || source
            .lines()
            .any(|line| line.trim() == format!("ARCH={name}"))
    {
        return None;
    }
    let source = source.replacen(
        ARCH_DEFAULT,
        &format!(
            "\t{pattern}) ARCH={name}; BITS=32; LIB_SUFFIX=; CHOST={triple} ;;\n{ARCH_DEFAULT}"
        ),
        1,
    );
    Some(source.replacen(
        CHOST_DEFAULT,
        &format!("\t\t{pattern}) echo {triple}; return ;;\n{CHOST_DEFAULT}"),
        1,
    ))
}

// nixvm accepts an infallible Fn for each mount. Prepare fallible mounts
// before handing them to the builder. Each builder here is run exactly once.
fn mount_once(fs: Box<dyn MountFs>) -> impl Fn() -> Box<dyn MountFs> {
    let fs = std::sync::Mutex::new(Some(fs));
    move || fs.lock().unwrap().take().expect("single sandbox execution")
}

pub(crate) fn squashfs_mount(path: &Path) -> Result<impl Fn() -> Box<dyn MountFs> + use<>, String> {
    let fs = FsToolMount::open_squashfs(path)
        .map_err(|e| format!("opening SquashFS {}: {e}", path.display()))?;
    Ok(mount_once(Box::new(fs)))
}

fn display_cmd(argv: &[String]) -> String {
    let s = argv
        .iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    if s.len() > 200 {
        format!("{}…", &s[..s.floor_char_boundary(200)])
    } else {
        s
    }
}

/// `fs` with the directories nixvm's synthetic filesystems are mounted on
/// (as `nixvm::azusa::Root` makes them), so `makeroot.sh` leaves them alone.
/// The package tree on its own, without the build's overlay, where apkg's
/// ioctls are answered: Azusa's read-only fallback for `/pkg/main`.
const PKG_MAIN_RO: &str = "/pkg/.main-ro";
/// [`PKG_MAIN_RO`] in the root filesystem, where it is mounted.
const PKG_MAIN_RO_DIR: &str = "pkg/.main-ro";

pub(crate) fn with_mount_points(mut fs: Box<dyn MountFs>) -> Box<dyn MountFs> {
    for dir in ["dev", "proc", "sys", "tmp", "pkg", "pkg/main"] {
        if fs.stat(dir).is_none() {
            let _ = fs.mkdir(dir, 0o755);
        }
    }
    let _ = fs.set_mode("tmp", 0o1777);
    fs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_helper_distinguishes_soft_and_hard_float() {
        let helper = r#"ARCH=$1
case $ARCH in
	armv7*|armv8l)
		ARCH=arm
		CHOST="armv7a-unknown-linux-gnueabihf"
		;;
	*)
		echo "Unsupported arch: $ARCH"
		exit 1
esac
chost_for_arch() {
	case "$1" in
		arm|armv7*|armv8l)
			echo armv7a-unknown-linux-gnueabihf ;;
	esac
}
"#;
        for arch in ["arm", "armv6"] {
            let target = arch_of(arch).unwrap();
            let patched = arm_arch_script(helper, &target);
            assert_eq!(patched.is_some(), arch == "armv6");
            let script = patched.as_deref().unwrap_or(helper);
            assert!(arm_arch_script(script, &target).is_none());
            let out = std::process::Command::new("bash")
                .args(["-c", &format!("{script}\necho $ARCH $CHOST $(chost_for_arch $ARCH) $(chost_for_arch armv8l) $(chost_for_arch armv7l)"), "test", "armv8l"])
                .output().unwrap();
            assert!(out.status.success());
            let chost = target.chost;
            assert_eq!(
                String::from_utf8(out.stdout).unwrap(),
                format!("{arch} {chost} {chost} {chost} armv7a-unknown-linux-gnueabihf\n")
            );
        }
    }

    #[test]
    fn legacy_recipe_helper_understands_linux32_arm() {
        let legacy = r#"ARCH=$1
case $ARCH in
	aarch64) ARCH=arm64 ;;
	*)
		echo "Unsupported arch: $ARCH"
		exit 1
esac
chost_for_arch() {
	case "$1" in
		*)
			echo "Unsupported arch: $1"
			exit 1
	esac
}
"#;
        let v6 = arm_arch_script(legacy, &arch_of("armv6").unwrap()).unwrap();
        assert!(v6.contains("ARCH=armv6; BITS=32; LIB_SUFFIX=; CHOST=armv6-unknown-linux-gnueabi"));
        let target = arch_of("arm").unwrap();
        let patched = arm_arch_script(legacy, &target).unwrap();
        assert!(arm_arch_script(&patched, &target).is_none());
        assert!(arm_arch_script("custom helper", &target).is_none());
        let output = std::process::Command::new("bash")
            .args([
                "-c",
                &format!("{patched}\necho \"$ARCH $BITS $CHOST $(chost_for_arch arm)\""),
                "test",
                "armv8l",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            output.stdout,
            b"arm 32 armv7a-unknown-linux-gnueabihf armv7a-unknown-linux-gnueabihf\n"
        );
    }

    #[test]
    fn malformed_squashfs_is_an_error() {
        let file =
            std::env::temp_dir().join(format!("apkg-invalid-{}.squashfs", std::process::id()));
        std::fs::write(&file, b"invalid").unwrap();
        let message = squashfs_mount(&file).err().unwrap();
        std::fs::remove_file(&file).unwrap();
        assert!(message.contains(&file.display().to_string()));
    }

    #[test]
    fn host_packages_are_off_when_offline() {
        use azusa::HostPkg;
        assert_eq!(host_packages(true, None), HostPkg::Off);
        assert_eq!(host_packages(true, Some("1")), HostPkg::Off);
        assert_eq!(host_packages(false, Some("0")), HostPkg::Off);
        assert_eq!(host_packages(false, Some("yes")), HostPkg::On);
    }

    #[test]
    fn canonical_target_names() {
        for (input, name) in [
            ("x86_64", "amd64"),
            ("aarch64", "arm64"),
            ("x86", "386"),
            ("arm", "arm"),
        ] {
            assert_eq!(canonical_arch(input).unwrap(), name);
            assert_eq!(arch_of(input).unwrap().platform, format!("linux.{name}"));
        }
        assert!(canonical_arch("unknown").is_err());
    }
}
