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

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nixvm::Arch;
use nixvm::image::{Connector, NetStream, PullOptions, pull_image_platform};
use nixvm::oci::Reference;
use nixvm::sandbox::{Network, Sandbox};
use sha2::{Digest, Sha256};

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

/// Verified locations of a distribution seed and its installed tools.
#[derive(Debug, serde::Serialize)]
#[non_exhaustive]
pub struct PreparedRoot {
    pub target: crate::TargetInfo,
    pub image: String,
    pub manifest_digest: String,
    pub root: PathBuf,
    pub tools: PathBuf,
    pub extra_packages: Vec<String>,
}

impl crate::Settings {
    /// Prepare the distribution image and tool layer used by a bootstrap
    /// build. Defaults to the pinned Debian image. Offline mode opens both
    /// cached layers without starting an installation or contacting a registry.
    ///
    /// # Errors
    /// Invalid target, unsigned root, failed install or unavailable layers.
    pub fn prepare_bootstrap(&self) -> Result<PreparedRoot, String> {
        if self.unsigned_root {
            return Err("unsigned roots do not use a distribution seed".into());
        }
        let target = self.target_info()?;
        let image = image_ref(self.bootstrap.as_deref().unwrap_or("debian"));
        let root = prepare_with_offline(
            &image,
            target.abi,
            &self.bootstrap_packages,
            &self.cache_dir,
            self.offline,
        )?;
        crate::export::check_archive(&root.lower)?;
        Image::open_read_only(&root.tools).map_err(|e| format!("{}: {e}", root.tools.display()))?;
        Ok(PreparedRoot {
            target,
            image,
            manifest_digest: root.manifest_digest,
            root: root.lower,
            tools: root.tools,
            extra_packages: self.bootstrap_packages.clone(),
        })
    }
}

/// A distribution root ready to build on: the image, and the layer with
/// the tools installed (an ext4 image, read-only from now on).
#[derive(Debug, Clone)]
pub struct DistroRoot {
    /// The platform-specific manifest, even for a tag or multi-platform index.
    pub manifest_digest: String,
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

/// Let nixvm use its digest-checked OCI cache, failing any requested network I/O.
#[derive(Debug)]
struct CacheOnly;

impl Connector for CacheOnly {
    fn connect(
        &self,
        _: &str,
        _: u16,
        _: Option<std::time::Duration>,
    ) -> rsurl::Result<Box<dyn NetStream>> {
        Err(std::io::Error::other("bootstrap image is not cached and --offline was given").into())
    }
}

/// Like [`prepare`], optionally requiring a cached root and tools layer.
/// For a floating tag, an offline build uses the last locally resolved manifest.
///
/// # Errors
/// The root or tools could not be prepared or are missing from the cache.
pub fn prepare_with_offline(
    image: &str,
    arch: &str,
    extra: &[String],
    cache_dir: &Path,
    offline: bool,
) -> Result<DistroRoot, String> {
    let target = crate::vm::arch_of(arch)?;
    let arch = target.name;
    let platform = target.distro;
    info!("Bootstrap root: {image} ({arch})");
    let mut opts = PullOptions::default();
    let mut reference = Reference::parse(image).map_err(|e| e.to_string())?;
    // nixvm caches manifests by digest. Keep the tag-to-manifest mapping
    // separately so an offline lookup never has to ask the registry.
    let tag = (!reference.is_digest()).then(|| {
        let key = hex::encode(Sha256::digest(format!("{reference} {arch}")));
        cache_dir.join("images").join(format!("{key}.digest"))
    });
    if offline {
        opts.connector = Some(Arc::new(CacheOnly));
        if let Some(path) = &tag {
            reference.reference = std::fs::read_to_string(path)
                .map_err(|e| format!("{image} ({arch}) is not cached for --offline: {e}"))?;
        }
    }
    let pulled = pull_image_platform(
        &reference.to_string(),
        platform,
        &cache_dir.join("images"),
        opts,
    )
    .map_err(|e| format!("pulling {image}: {e}"))?;
    if !offline && let Some(path) = tag {
        crate::image::copy_atomic(&mut pulled.manifest_digest.as_bytes(), &path)
            .map_err(|e| format!("caching the digest of {image}: {e}"))?;
    }
    let root = DistroRoot {
        manifest_digest: pulled.manifest_digest.clone(),
        lower: pulled.path.clone(),
        tools: PathBuf::new(),
        cpu: platform.arch(),
        linux32: platform.is_arm32(),
    };

    // the tools layer, named by what's in it
    let mut packages: Vec<String> = extra.to_vec();
    if arch == "386" {
        packages.extend(["gcc-multilib".into(), "g++-multilib".into()]);
    }
    packages.sort();
    let key = format!("v2 {} {}", pulled.manifest_digest, packages.join(" "));
    let digest = hex::encode(Sha256::digest(key.as_bytes()));
    let dir = cache_dir.join("bootstrap");
    let tools = dir.join(format!("{}.{arch}.ext4", &digest[..16]));
    let root = DistroRoot { tools, ..root };
    if root.tools.is_file() {
        return Ok(root);
    }
    if offline {
        return Err(format!(
            "bootstrap tools for {image} ({arch}) are not cached at {} and --offline was given",
            root.tools.display()
        ));
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;

    install_once(&root.tools, |tmp| {
        info!("Installing the build tools in the bootstrap root (once)...");
        let err = |e| format!("{}: {e}", tmp.display());
        let layer = Image::create(tmp, 32 << 30).map_err(err)?;
        run_setup(&root, &layer, &install_script(&packages))?;
        layer.flush().map_err(err)
    })?;
    Ok(root)
}

// Keep the lock inode stable for other waiters. Warm cache hits bypass
// this path entirely and distinct tool sets can be built concurrently.
fn install_once(
    tools: &Path,
    install: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let lock_path = tools.with_extension("lock");
    let err = |e| format!("locking {}: {e}", lock_path.display());
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(err)?;
    if let Err(e) = lock.try_lock() {
        match e {
            fs::TryLockError::WouldBlock => {
                info!("Waiting for another process to install {}", tools.display());
                lock.lock().map_err(err)?;
            }
            fs::TryLockError::Error(e) => return Err(err(e)),
        }
    }
    if tools.is_file() {
        return Ok(());
    }
    let tmp = tools.with_extension("installing");
    let _ = fs::remove_file(&tmp);
    let result = install(&tmp)
        .and_then(|()| fs::rename(&tmp, tools).map_err(|e| format!("{}: {e}", tools.display())));
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(format!("installing the build tools: {e}"));
    }
    Ok(())
}

/// The shell script installing the tools, with whichever package manager
/// the root has; `extra` named in that manager's terms.
fn install_script(extra: &[String]) -> String {
    let deb = DEBIAN_PACKAGES.join(" ");
    let apk = ALPINE_PACKAGES.join(" ");
    let extra = extra
        .iter()
        .map(|p| crate::util::shell_quote(p))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "set -e\n\
if command -v apt-get >/dev/null; then\n\
  export DEBIAN_FRONTEND=noninteractive\n\
  A='apt-get -o APT::Sandbox::User=root -o Dpkg::Use-Pty=0 -q -y'\n\
  $A update\n\
  $A install --no-install-recommends {deb} {extra}\n\
  $A clean\n\
elif command -v apk >/dev/null; then\n\
  apk add --no-cache {apk} {extra}\n\
else\n\
  echo 'no apt-get or apk in this root: install the tools yourself' >&2; exit 1\n\
fi\n"
    )
}

/// Run `script` as root on `root` with `layer` taking the changes.
fn run_setup(root: &DistroRoot, layer: &Image, script: &str) -> Result<(), String> {
    let lower = crate::vm::squashfs_mount(&root.lower)?;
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
            crate::vm::with_mount_points(Box::new(nixvm::fs::Overlay::new(
                lower(),
                Box::new(upper.clone()),
            )))
        })
        .env("PATH=/usr/sbin:/usr/bin:/sbin:/bin")
        .env("HOME=/root")
        .cwd("/")
        .command(argv)
        // Keep progress out of machine-readable preparation reports.
        .stdout(std::io::stderr())
        .stderr(std::io::stderr())
        .execute()
        .map_err(|e| format!("sandbox: {e}"))?;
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
[ -x /bin/bash ] && ln -sf bash /bin/sh
# Debian resets PATH in /etc/profile. Select the i386 multilib wrappers
# for login shells as well as for the compiler aliases below.
if [ -x /build/bin/gcc ]; then
  export PATH=/build/bin:$PATH
  mkdir -p /etc/profile.d
  echo 'export PATH=/build/bin:$PATH' >/etc/profile.d/apkg-multilib.sh
fi
for t in gcc g++ cc c++ cpp ar as ld ld.bfd nm objcopy objdump ranlib readelf size strings strip gcc-ar gcc-nm gcc-ranlib; do
  p=$(command -v "$t" 2>/dev/null) || continue
  [ -e "/usr/bin/$C-$t" ] || ln -s "$p" "/usr/bin/$C-$t"
done
# Keep both aliases replaceable when archive_load installs a real package.
pkg() {
  [ -e "/pkg/main/$1.linux.$A" ] || [ -e "/pkg/main/$1" ] && return 1
  mkdir -p "/pkg/main/.bootstrap-$1"
  ln -s ".bootstrap-$1" "/pkg/main/$1.linux.$A"
  ln -s "$1.linux.$A" "/pkg/main/$1"
}
if pkg azusa.symlinks.core; then
  S=/pkg/main/azusa.symlinks.core.linux.$A
  mkdir -p "$S/pkgconfig" "$S/share" "$S/bin"
  ln -s /usr/share/aclocal "$S/share/aclocal"
  for d in /usr/lib/pkgconfig /usr/share/pkgconfig /usr/lib/*/pkgconfig /usr/local/lib/pkgconfig \
           /pkg/main/*.dev.linux.$A/pkgconfig /pkg/main/*.libs.linux.$A/lib*/pkgconfig; do
    [ -d "$d" ] || continue
    for f in "$d"/*.pc; do [ -e "$f" ] && ln -sf "$f" "$S/pkgconfig/"; done
  done
fi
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
    let sub_at = (2..parts.len() - 1)
        .find(|&i| SUBS.contains(&parts[i]))
        .unwrap_or(2);
    let base = parts[..=sub_at].join(".");
    Some([base.clone(), format!("{base}.{os}.{arch}")])
}

/// Resolve every version prefix against the whole set, regardless of
/// directory order. Sort by the version without its OS and architecture.
pub(crate) fn alias_targets<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> BTreeMap<String, &'a str> {
    let mut packages = Vec::new();
    for name in names {
        let Some([base, qualified]) = aliases(name) else {
            continue;
        };
        let suffix = &qualified[base.len()..];
        let Some(bare) = name.strip_suffix(suffix) else {
            continue;
        };
        // At equal versions prefer a platform-specific package. With
        // one wildcard prefer the OS-specific image (e.g. linux.any).
        let specificity = (!suffix.starts_with(".any."), !suffix.ends_with(".any"));
        packages.push((name, bare, base.len(), specificity));
    }
    packages.sort_by(|(a, av, _, sa), (b, bv, _, sb)| {
        crate::util::compare_versions(av, bv)
            .then_with(|| sa.cmp(sb))
            .then_with(|| a.cmp(b))
    });

    let mut links = BTreeMap::new();
    for (name, bare, base_len, _) in packages {
        let suffix = &name[bare.len()..];
        for (i, _) in bare[base_len..].match_indices('.') {
            let prefix = &bare[..base_len + i];
            links.insert(prefix.to_string(), name);
            links.insert(format!("{prefix}{suffix}"), name);
        }
        links.insert(bare.to_string(), name);
    }
    links
}

/// Set aliases for each batch of packages installed in the guest. A new
/// archive supersedes the previous links, but never a real mount point.
pub(crate) fn link_packages<'a>(
    image: &Image,
    upper: &str,
    names: impl IntoIterator<Item = &'a str>,
) -> Result<(), String> {
    for (alias, target) in alias_targets(names) {
        let link = format!("{upper}/{alias}");
        let err = |e| format!("linking {link} to {target}: {e}");
        if let Some(meta) = image.lstat(&link) {
            if !meta.is_symlink() {
                continue;
            }
            image.remove(&link).map_err(err)?;
        }
        image.symlink(target, &link).map_err(err)?;
    }
    Ok(())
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
    fn portable_versions_keep_their_qualified_aliases() {
        let exact = "data.foo.core.7.linux.amd64";
        let portable = "data.foo.core.7.linux.any";
        let any = "data.foo.core.8.any.any";
        for names in [[exact, portable, any], [any, portable, exact]] {
            let links = alias_targets(names);
            assert_eq!(links["data.foo.core"], any);
            assert_eq!(links["data.foo.core.7"], exact);
            assert_eq!(links["data.foo.core.linux.any"], portable);
            assert_eq!(links["data.foo.core.linux.amd64"], exact);
        }
    }

    #[test]
    fn newest_version_wins_each_prefix_in_either_order() {
        let latest = "sys-libs.zlib.libs.2.0.linux.arm";
        let newest_1 = "sys-libs.zlib.libs.1.10.linux.arm";
        let older = "sys-libs.zlib.libs.1.9.linux.arm";
        for names in [[latest, newest_1, older], [older, newest_1, latest]] {
            let links = alias_targets(names);
            assert_eq!(links["sys-libs.zlib.libs"], latest);
            assert_eq!(links["sys-libs.zlib.libs.linux.arm"], latest);
            assert_eq!(links["sys-libs.zlib.libs.1"], newest_1);
            assert_eq!(links["sys-libs.zlib.libs.1.linux.arm"], newest_1);
            assert_eq!(links["sys-libs.zlib.libs.1.9"], older);
        }
    }

    #[test]
    fn loading_an_archive_updates_aliases_but_preserves_real_mounts() {
        let path = std::env::temp_dir().join(format!("apkg-archive-{}.ext4", std::process::id()));
        let img = Image::create(&path, 64 << 20).unwrap();
        std::fs::remove_file(&path).unwrap();
        let old = "demo.pkg.core.2.linux.amd64";
        let new = "demo.pkg.core.1.1.linux.amd64";
        let exact = "/demo.pkg.core.1.linux.amd64";
        img.mkdir_all(exact, 0o755).unwrap();
        link_packages(&img, "", [old]).unwrap();
        assert_eq!(img.readlink("/demo.pkg.core").unwrap(), old);
        link_packages(&img, "", [new]).unwrap();
        for link in [
            "/demo.pkg.core",
            "/demo.pkg.core.linux.amd64",
            "/demo.pkg.core.1",
        ] {
            assert_eq!(img.readlink(link).unwrap(), new);
        }
        assert!(img.is_dir(exact));
    }

    #[test]
    fn concurrent_installation_publishes_once_and_recovers_from_failure() {
        use std::sync::{
            Barrier,
            atomic::{AtomicUsize, Ordering},
        };
        let dir = std::env::temp_dir().join(format!("apkg-tools-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let tools = dir.join("tools.ext4");
        let err = install_once(&tools, |tmp| {
            fs::write(tmp, b"partial").unwrap();
            Err("interrupted".into())
        })
        .unwrap_err();
        assert!(err.contains("interrupted"));
        assert!(!tools.exists() && !tools.with_extension("installing").exists());
        let count = AtomicUsize::new(0);
        let start = Barrier::new(6);
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    start.wait();
                    install_once(&tools, |tmp| {
                        count.fetch_add(1, Ordering::SeqCst);
                        fs::write(tmp, b"ready").unwrap();
                        Ok(())
                    })
                    .unwrap();
                    assert_eq!(fs::read(&tools).unwrap(), b"ready");
                });
            }
        });
        assert_eq!(count.load(Ordering::SeqCst), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn offline_bootstrap_refuses_cache_misses() {
        let cache = std::env::temp_dir().join(format!("apkg-cold-{}", std::process::id()));
        for image in [DEBIAN, "debian:trixie"] {
            let e = prepare_with_offline(image, "amd64", &[], &cache, true).unwrap_err();
            assert!(e.contains("--offline"), "{e}");
        }
        assert!(!cache.join("bootstrap").exists());
    }

    #[test]
    fn images() {
        assert_eq!(image_ref(""), DEBIAN);
        assert_eq!(image_ref("alpine"), nixvm::image::ALPINE);
        assert_eq!(image_ref("debian:12"), "debian:12");
    }
}
