//! Bootstrap mode: building on a distribution's root instead of AzusaOS's.
//!
//! An Azusa build needs the Azusa package tree, served by apkg. To build
//! where there is none yet (a new architecture), or while apkg or a critical
//! package is broken, bootstrap mode runs the build on a stock distribution
//! root pulled from a container registry (Debian by default: glibc, as Azusa
//! is), with its compilers and tools installed once by its package manager
//! and kept as a layer of its own.
//!
//! The build itself is the same: recipes write to `/pkg/main/…`, packages
//! are made the same way. `/pkg/main` holds only what's given with
//! `--unsigned` (each package mounted read-only, with apkg's version-less
//! names), so packages built this way feed the next build; and a few names
//! the build steps use are pointed at the distribution's files (see
//! [`SHIM`]).

use std::io::Write as _;
use std::path::{Path, PathBuf};

use nixvm::Arch;
use nixvm::image::{PullOptions, pull_image_platform};
use nixvm::oci::Platform;
use nixvm::sandbox::{Network, Sandbox};

use crate::image::Image;
use crate::info;

/// Debian's slim root (13, trixie), pinned: glibc, like Azusa.
pub const DEBIAN: &str = "docker.io/library/debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0";

/// What a bootstrap root gets installed, Debian's names.
const DEBIAN_PACKAGES: &[&str] = &[
    "build-essential",
    "autoconf",
    "automake",
    "autopoint",
    "libtool",
    "pkgconf",
    "cmake",
    "meson",
    "ninja-build",
    "bison",
    "flex",
    "gawk",
    "texinfo",
    "gettext",
    "python3",
    "perl",
    "bc",
    "file",
    "patch",
    "patchelf",
    "squashfs-tools",
    "wget",
    "curl",
    "ca-certificates",
    "git",
    "xz-utils",
    "bzip2",
    "zstd",
    "lzip",
    "unzip",
    "rsync",
    "cpio",
    "autotools-dev",
];

/// The same, Alpine's names.
const ALPINE_PACKAGES: &[&str] = &[
    "build-base",
    "bash",
    "coreutils",
    "autoconf",
    "automake",
    "gettext-dev",
    "libtool",
    "pkgconf",
    "cmake",
    "meson",
    "samurai",
    "bison",
    "flex",
    "gawk",
    "texinfo",
    "python3",
    "perl",
    "bc",
    "file",
    "patch",
    "patchelf",
    "squashfs-tools",
    "wget",
    "curl",
    "ca-certificates",
    "git",
    "xz",
    "bzip2",
    "zstd",
    "lzip",
    "unzip",
    "rsync",
    "cpio",
    "gnuconfig",
    "util-linux-misc",
];

/// The image to use for a `--bootstrap` value: `debian` (or nothing) and
/// `alpine` name pinned images, anything else is a registry reference.
pub fn image_ref(name: &str) -> String {
    match name {
        "" | "debian" => DEBIAN.to_string(),
        "alpine" => nixvm::image::ALPINE.to_string(),
        other => other.to_string(),
    }
}

/// The registry platform of an Azusa arch.
fn platform(arch: &str) -> Result<Platform, String> {
    match arch {
        "amd64" => Ok(Platform::Amd64),
        "arm64" => Ok(Platform::Arm64),
        "arm" => Ok(Platform::ArmV7),
        _ => Err(format!("no bootstrap root for arch {arch}")),
    }
}

/// A distribution root ready to build on: the image, and the layer with
/// the tools installed (an ext4 image, read-only from now on).
#[derive(Debug, Clone)]
pub struct DistroRoot {
    /// The image's root, a squashfs file in nixvm's image cache.
    pub lower: PathBuf,
    /// The tools layer.
    pub tools: PathBuf,
    /// The guest CPU.
    pub cpu: Arch,
    /// 32-bit programs on a 64-bit guest: run under `setarch linux32`, so
    /// `uname -m` (and `config.guess`) tell the 32-bit machine.
    pub linux32: bool,
}

/// Pull `image` for `arch` (unless cached), and install the build tools
/// in a layer of their own (unless done already), under `cache_dir`.
///
/// # Errors
/// The pull or the installation failed.
pub fn prepare(
    image: &str,
    arch: &str,
    extra: &[String],
    cache_dir: &Path,
) -> Result<DistroRoot, String> {
    let platform = platform(arch)?;
    info!("Bootstrap root: {image} ({arch})");
    // (nixvm doesn't export PullProgress, to report how far the pull is)
    let opts = PullOptions::default();
    let pulled = pull_image_platform(image, platform, &cache_dir.join("images"), opts)
        .map_err(|e| format!("pulling {image}: {e}"))?;
    let root = DistroRoot {
        lower: pulled.path.clone(),
        tools: PathBuf::new(),
        cpu: platform.arch(),
        linux32: platform.is_arm32(),
    };

    // the tools layer, named by what's in it
    let mut packages: Vec<String> = extra.to_vec();
    packages.sort();
    let key = format!("v1 {} {}", pulled.manifest_digest, packages.join(" "));
    let digest = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(key.as_bytes()))
    };
    let dir = cache_dir.join("bootstrap");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tools = dir.join(format!("{}.{arch}.ext4", &digest[..16]));
    let root = DistroRoot { tools, ..root };
    if root.tools.exists() {
        return Ok(root);
    }

    info!("Installing the build tools in the bootstrap root (once)...");
    let tmp = root
        .tools
        .with_extension(format!("tmp{}", std::process::id()));
    let layer = Image::create(&tmp, 32 << 30).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let script = install_script(&packages);
    let res = run_setup(&root, &layer, &script);
    let res = res.and_then(|()| layer.flush().map_err(|e| format!("{}: {e}", tmp.display())));
    drop(layer);
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("installing the build tools: {e}"));
    }
    std::fs::rename(&tmp, &root.tools).map_err(|e| format!("{}: {e}", root.tools.display()))?;
    Ok(root)
}

/// The shell script installing the tools, with whichever package manager
/// the root has; `extra` named in that manager's terms.
fn install_script(extra: &[String]) -> String {
    let deb = DEBIAN_PACKAGES.join(" ");
    let apk = ALPINE_PACKAGES.join(" ");
    let extra = extra.join(" ");
    format!(
        "set -e\n\
if command -v apt-get >/dev/null; then\n\
  export DEBIAN_FRONTEND=noninteractive\n\
  # nixvm#35: [ -x \"\" ] is true, so maintainer scripts run the optional\n\
  # tools they test for with [ -x \"`command -v tool`\" ]\n\
  mkdir -p /usr/local/bin /usr/local/sbin\n\
  printf '#!/bin/sh\\nexit 0\\n' >/usr/local/bin/update-menus\n\
  chmod 755 /usr/local/bin/update-menus\n\
  # nixvm#36: a #! script run through a symlink gets the target as $0\n\
  for n in update-updmap update-fmtutil; do\n\
    printf '#!/bin/sh\\nexec sh -c \". /usr/sbin/update-tl-stacked-conffile\" %s \"$@\"\\n' $n >/usr/local/sbin/$n\n\
    chmod 755 /usr/local/sbin/$n\n\
  done\n\
  A='apt-get -o APT::Sandbox::User=root -o Dpkg::Use-Pty=0 -q -y'\n\
  A=\"$A -o DPkg::Path=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\"\n\
  $A update\n\
  $A install --no-install-recommends {deb} {extra}\n\
  $A clean\n\
  rm -f /usr/local/bin/update-menus /usr/local/sbin/update-updmap /usr/local/sbin/update-fmtutil\n\
elif command -v apk >/dev/null; then\n\
  apk add --no-cache {apk} {extra}\n\
else\n\
  echo 'no apt-get or apk in this root: install the tools yourself' >&2; exit 1\n\
fi\n"
    )
}

/// Run `script` as root on `root` with `layer` taking the changes.
fn run_setup(root: &DistroRoot, layer: &Image, script: &str) -> Result<(), String> {
    let lower = root.lower.clone();
    let upper = layer.mount("/");
    let mut argv = vec!["/bin/sh".to_string(), "-c".into(), script.into()];
    if root.linux32 {
        argv.splice(0..0, ["/usr/bin/setarch".to_string(), "linux32".into()]);
    }
    let outcome = Sandbox::builder()
        .arch(root.cpu)
        .no_work_dir()
        .network(Network::Host)
        .mount("/", move || {
            let lower = nixvm::fs::FsToolMount::open_squashfs(&lower)
                .map(|m| Box::new(m) as Box<dyn nixvm::fs::MountFs>)
                .unwrap_or_else(|_| Box::new(nixvm::fs::TmpFs::new()));
            crate::vm::with_mount_points(Box::new(nixvm::fs::Overlay::new(
                lower,
                Box::new(upper.clone()),
            )))
        })
        .env("PATH=/usr/sbin:/usr/bin:/sbin:/bin")
        .env("HOME=/root")
        .cwd("/")
        .command(argv)
        .stdout(std::io::stdout())
        .stderr(std::io::stderr())
        .execute()
        .map_err(|e| format!("sandbox: {e}"))?;
    let _ = std::io::stdout().flush();
    if outcome.success() {
        Ok(())
    } else {
        Err(format!("exit code {}", outcome.exit_code))
    }
}

/// The names the build steps expect in `/pkg/main`, pointed at the
/// distribution's files when nothing given with `--unsigned` has them, and
/// `/bin/sh` made bash, as on Azusa, and the toolchain under Azusa's
/// `CHOST` names (`x86_64-pc-linux-gnu-gcc`…),
/// which builds look for: run in the guest before the build, `$A` being the
/// Azusa arch and `$C` its `CHOST`.
pub const SHIM: &str = r#"set -e
# Azusa's sh is bash, and scripts with #!/bin/sh use bash's builtins
[ -x /bin/bash ] && ln -sf bash "$(readlink -f /bin/sh)"
for t in gcc g++ cc c++ cpp ar as ld ld.bfd nm objcopy objdump ranlib readelf size strings strip gcc-ar gcc-nm gcc-ranlib; do
  p=$(command -v "$t" 2>/dev/null) || continue
  [ -e "/usr/bin/$C-$t" ] || ln -s "$p" "/usr/bin/$C-$t"
done
S=/pkg/main/azusa.symlinks.core.linux.$A
mkdir -p "$S/pkgconfig" "$S/share" "$S/bin"
[ -e "$S/share/aclocal" ] || ln -s /usr/share/aclocal "$S/share/aclocal"
for d in /usr/lib/pkgconfig /usr/share/pkgconfig /usr/lib/*/pkgconfig /usr/local/lib/pkgconfig \
         /pkg/main/*.dev.*/pkgconfig /pkg/main/*.libs.*/lib*/pkgconfig; do
  [ -d "$d" ] || continue
  for f in "$d"/*.pc; do [ -e "$f" ] && ln -sf "$f" "$S/pkgconfig/"; done
done
[ -e /pkg/main/azusa.symlinks.core ] || ln -s "azusa.symlinks.core.linux.$A" /pkg/main/azusa.symlinks.core
# a package of what the distribution has, under both of apkg's names
pkg() {
  [ -e "/pkg/main/$1.linux.$A" ] || [ -e "/pkg/main/$1" ] && return 1
  mkdir -p "/pkg/main/$1.linux.$A"
  ln -s "$1.linux.$A" "/pkg/main/$1"
}
if pkg sys-devel.gnuconfig.core; then
  G=/pkg/main/sys-devel.gnuconfig.core/share/gnuconfig
  mkdir -p "$G"
  for f in config.sub config.guess; do
    for s in /usr/share/misc /usr/share/gnuconfig /usr/share/automake-*; do
      [ -e "$s/$f" ] && { cp "$s/$f" "$G/"; break; }
    done
  done
fi
if pkg dev-util.patchelf.core; then
  mkdir -p /pkg/main/dev-util.patchelf.core/bin
  ln -s "$(command -v patchelf)" /pkg/main/dev-util.patchelf.core/bin/patchelf
fi
if pkg sys-libs.glibc.core; then
  mkdir -p /pkg/main/sys-libs.glibc.core/sbin
  ln -s "$(command -v ldconfig || echo /sbin/ldconfig)" /pkg/main/sys-libs.glibc.core/sbin/ldconfig
fi
true
"#;

/// Name parts of a package image `<category>.<name>.<sub>.<version>.<os>.<arch>`:
/// the version-less names apkg would give it (`<category>.<name>.<sub>` and
/// the same with `.<os>.<arch>`), `None` when it doesn't read as one.
pub fn aliases(name: &str) -> Option<[String; 2]> {
    const SUBS: &[&str] = &["core", "libs", "dev", "doc", "fonts", "mod"];
    let mut parts: Vec<&str> = name.split('.').collect();
    if parts.len() < 6 {
        return None;
    }
    let arch = parts.pop()?;
    let os = parts.pop()?;
    let sub_at = (2..parts.len()).find(|&i| SUBS.contains(&parts[i]))?;
    let base = parts[..=sub_at].join(".");
    Some([base.clone(), format!("{base}.{os}.{arch}")])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_less_names() {
        assert_eq!(
            aliases("sys-libs.zlib.libs.1.4.linux.arm").unwrap(),
            [
                "sys-libs.zlib.libs".to_string(),
                "sys-libs.zlib.libs.linux.arm".to_string()
            ]
        );
        assert!(aliases("foo.squashfs").is_none());
    }

    #[test]
    fn images() {
        assert_eq!(image_ref(""), DEBIAN);
        assert_eq!(image_ref("alpine"), nixvm::image::ALPINE);
        assert_eq!(image_ref("debian:12"), "debian:12");
    }
}
