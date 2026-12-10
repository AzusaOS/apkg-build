//! The build sandbox: an AzusaOS userland run by nixvm.
//!
//! Each command runs in a fresh nixvm sandbox over the same state, so a
//! build's commands see each other's results:
//!
//! * `/` is a writable root kept in a host directory, initialized by
//!   AzusaOS's `makeroot.sh` on the first command (see [`nixvm::azusa`]);
//! * `/pkg/main` is the signed package tree (fetched on demand and cached in
//!   `~/.nixvm/apkg`) under a writable overlay, as the bubblewrap sandbox of
//!   `common/env.sh` sets it up — `archive_load` installs into it;
//! * host directories are mounted where the build expects them (the build
//!   directory at `/build`, the package output at `/tmp/apkg`, …).
//!
//! What lives in host directories is shown as root's (see [`OwnerMap`]).

use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use nixvm::Arch;
use nixvm::azusa::{self, Azusa};
use nixvm::fs::{MountFs, Overlay, Passthrough, TmpFs};
use nixvm::sandbox::{Capture, Network, Sandbox, SandboxBuilder};

use crate::info;
use crate::ownmap::OwnerMap;
use crate::util::shell_quote;

/// A host directory mounted in the guest.
#[derive(Debug, Clone)]
pub struct HostMount {
    pub host: PathBuf,
    pub guest: String,
    /// Read-only, or writable with changes kept in memory for one command
    /// (`scratch`).
    pub read_only: bool,
    pub scratch: bool,
}

/// Where a command's stdout goes.
pub enum Output<'a> {
    /// The host's stdout.
    Inherit,
    /// Collected.
    Capture(&'a mut String),
}

/// The sandbox a package is built in.
#[derive(Debug)]
pub struct Vm {
    az: Azusa,
    platform: &'static str,
    state: PathBuf,
    mounts: Vec<HostMount>,
    ncpus: usize,
    mem_bytes: Option<u64>,
    uid: u32,
    gid: u32,
}

/// What a build for an Azusa arch runs on: the guest CPU nixvm emulates and
/// the package platform `/pkg/main` (and the root) is made of.
#[derive(Debug, Clone, Copy)]
pub struct Target {
    pub cpu: Arch,
    pub platform: &'static str,
}

/// The target of an Azusa arch name. i386 runs as i386 programs in an
/// x86-64 guest (nixvm's ia32 compat layer); 32-bit ARM has no nixvm guest.
pub fn arch_of(name: &str) -> Result<Target, String> {
    let (cpu, platform) = match name {
        "amd64" | "x86_64" => (Arch::X86_64, "linux.amd64"),
        "arm64" | "aarch64" => (Arch::Aarch64, "linux.arm64"),
        "386" => (Arch::X86_64, "linux.386"),
        "arm" => return Err("arch arm (32-bit) is not supported by nixvm".into()),
        _ => return Err(format!("unsupported arch: {name}")),
    };
    Ok(Target { cpu, platform })
}

/// The host's architecture, as Azusa names it.
pub fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86" => "386",
        _ => "amd64",
    }
}

/// Open the AzusaOS package database for `target`.
pub fn open_db(target: Target, offline: bool) -> Result<Azusa, String> {
    open_db_with(target, offline, None)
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
    if unsigned.is_none() && target.platform == azusa::platform(target.cpu) {
        let opts = azusa::OpenOptions {
            arch: target.cpu,
            offline,
            ..azusa::OpenOptions::default()
        };
        return azusa::open_with(&azusa::default_cache_dir(), &opts).map_err(err);
    }
    // A platform nixvm has no guest of its own for, or unsigned packages
    // (which nixvm's options don't take, nor the host's /pkg/main has):
    // the index opened as open_with does, run on `target.cpu`.
    let mut cfg = apkg::Config::new(azusa::DATABASE, azusa::default_cache_dir());
    cfg.archos = apkg::ArchOs::parse(target.platform).expect("a valid platform");
    cfg.offline = offline;
    cfg.unsigned = unsigned.map(Path::to_path_buf);
    let db = apkg::Db::open(cfg).map_err(err)?;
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
    /// A sandbox whose state (root and `/pkg/main` changes) lives in `state`,
    /// emptied first (its `root` and `pkg-main`; what else is there stays
    /// until [`Vm::cleanup`]).
    pub fn new(
        az: Azusa,
        platform: &'static str,
        state: &Path,
        mounts: Vec<HostMount>,
    ) -> Result<Self, String> {
        for sub in ["root", "pkg-main"] {
            let d = state.join(sub);
            crate::util::remove_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
            std::fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        // common/init.sh's envcheck wants proof of a sandboxed /pkg/main.
        let _ = std::fs::create_dir_all(state.join("root/.pkg-main-rw"));
        let md = std::fs::metadata(state).map_err(|e| e.to_string())?;
        Ok(Self {
            az,
            platform,
            state: state.to_path_buf(),
            mounts,
            ncpus: std::thread::available_parallelism().map_or(1, usize::from),
            mem_bytes: None,
            uid: md.uid(),
            gid: md.gid(),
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

    /// Host path of the guest's `/pkg/main` overlay upper directory.
    pub fn pkg_main_upper(&self) -> PathBuf {
        self.state.join("pkg-main")
    }

    /// Remove the sandbox's state.
    pub fn cleanup(&self) {
        let _ = crate::util::remove_all(&self.state);
    }

    fn builder(&self, cwd: &str, argv: Vec<String>) -> SandboxBuilder {
        let (uid, gid) = (self.uid, self.gid);
        let root = self.state.join("root");
        let pkg_main = self.pkg_main_upper();
        let az = self.az.clone();
        let mut b = Sandbox::builder()
            .arch(self.az.arch())
            .no_work_dir()
            .ncpus(self.ncpus)
            .network(Network::Host)
            .mount("/", move || {
                let upper = OwnerMap::new(Passthrough::new(&root), uid, gid);
                with_mount_points(Box::new(Overlay::new(
                    Box::new(TmpFs::new()),
                    Box::new(upper),
                )))
            })
            .mount(azusa::PKG_MAIN, move || {
                let upper = OwnerMap::new(Passthrough::new(&pkg_main), uid, gid);
                Box::new(Overlay::new(az.pkg_fs(), Box::new(upper))) as Box<dyn MountFs>
            });
        for m in &self.mounts {
            let host = m.host.clone();
            let (ro, scratch) = (m.read_only, m.scratch);
            b = b.mount(m.guest.clone(), move || -> Box<dyn MountFs> {
                if scratch {
                    let lower = OwnerMap::new(Passthrough::read_only(&host), uid, gid);
                    Box::new(Overlay::new(Box::new(lower), Box::new(TmpFs::new())))
                } else if ro {
                    Box::new(OwnerMap::new(Passthrough::read_only(&host), uid, gid))
                } else {
                    Box::new(OwnerMap::new(Passthrough::new(&host), uid, gid))
                }
            });
        }
        if let Some(m) = self.mem_bytes {
            b = b.mem_bytes(m);
        }
        b.cwd(cwd).command(self.pid1(argv))
    }

    /// PID 1's argv: nixvm's, for a root of `self.platform`'s packages.
    fn pid1(&self, mut argv: Vec<String>) -> Vec<String> {
        if self.platform == "linux.386" {
            // An i686 machine to uname -m, config.guess and common/arch.sh.
            argv.splice(0..0, ["/usr/bin/setarch".to_string(), "i686".into()]);
        }
        let mut pid1 = self.az.pid1(argv);
        let native = azusa::platform(self.az.arch());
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
        let mut b = self.builder(cwd, full).stderr(std::io::stderr());
        let cap = Capture::new();
        b = match out {
            Output::Inherit => b.stdout(std::io::stdout()),
            Output::Capture(_) => b.stdout(cap.writer()),
        };
        let outcome = b.execute().map_err(|e| format!("sandbox: {e}"))?;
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
        let mut b = self.builder(cwd, argv);
        for kv in env {
            b = b.env(kv.clone());
        }
        b.run().map_err(|e| format!("sandbox: {e}"))
    }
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
fn with_mount_points(mut fs: Box<dyn MountFs>) -> Box<dyn MountFs> {
    for dir in ["dev", "proc", "sys", "tmp", "pkg", "pkg/main"] {
        if fs.stat(dir).is_none() {
            let _ = fs.mkdir(dir, 0o755);
        }
    }
    let _ = fs.set_mode("tmp", 0o1777);
    fs
}
