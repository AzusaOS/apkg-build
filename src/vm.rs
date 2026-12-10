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
    state: PathBuf,
    mounts: Vec<HostMount>,
    ncpus: usize,
    mem_bytes: Option<u64>,
    uid: u32,
    gid: u32,
}

/// The guest architecture of an Azusa arch name.
pub fn arch_of(name: &str) -> Result<Arch, String> {
    match name {
        "amd64" | "x86_64" => Ok(Arch::X86_64),
        "arm64" | "aarch64" => Ok(Arch::Aarch64),
        "386" => Err("arch 386 is not supported by the nixvm sandbox".into()),
        _ => Err(format!("unsupported arch: {name}")),
    }
}

/// The host's architecture, as Azusa names it.
pub fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86" => "386",
        _ => "amd64",
    }
}

/// Open the AzusaOS package database for `arch`.
pub fn open_db(arch: Arch, offline: bool) -> Result<Azusa, String> {
    azusa::apkg::set_quiet(std::env::var_os("APKG_BUILD_APKG_LOG").is_none());
    let opts = azusa::OpenOptions {
        arch,
        offline,
        ..azusa::OpenOptions::default()
    };
    azusa::open_with(&azusa::default_cache_dir(), &opts)
        .map_err(|e| format!("failed to open the AzusaOS package database: {e}"))
}

impl Vm {
    /// A sandbox whose state (root and `/pkg/main` changes) lives in `state`,
    /// emptied first.
    pub fn new(az: Azusa, state: &Path, mounts: Vec<HostMount>) -> Result<Self, String> {
        crate::util::remove_all(state).map_err(|e| format!("{}: {e}", state.display()))?;
        for sub in ["root", "pkg-main"] {
            std::fs::create_dir_all(state.join(sub))
                .map_err(|e| format!("{}: {e}", state.display()))?;
        }
        // common/init.sh's envcheck wants proof of a sandboxed /pkg/main.
        let _ = std::fs::create_dir_all(state.join("root/.pkg-main-rw"));
        let md = std::fs::metadata(state).map_err(|e| e.to_string())?;
        Ok(Self {
            az,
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
                Box::new(Overlay::new(
                    Box::new(OwnerMap::readlink_fix(az.pkg_fs())),
                    Box::new(upper),
                )) as Box<dyn MountFs>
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
        // nixvm 0.0.13's sendfile and copy_file_range write at the file
        // offset even to an O_APPEND file: `cat src >> f` overwrites f's
        // start (truncating every configure's config.status). Refused, tools
        // fall back to read/write, which is right.
        let policy = nixvm::policy::SyscallPolicy::parse("copy_file_range:ENOSYS,sendfile:ENOSYS")
            .expect("a valid syscall policy");
        b = b.syscall_policy(policy);
        if let Some(m) = self.mem_bytes {
            b = b.mem_bytes(m);
        }
        b.cwd(cwd).command(self.az.pid1(argv))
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
