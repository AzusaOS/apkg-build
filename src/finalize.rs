//! After `make install`: fix ELF interpreters, organize the install into
//! sub-packages (core, libs, dev, doc, fonts, mod), and archive each as a
//! SquashFS package.
//!
//! The install directory (`$D`) is a host directory, so the file shuffling
//! happens here on the host; tools (patchelf, ldconfig, objcopy,
//! mksquashfs) run in the guest. Symlinks in `$D` point to `/pkg/main/…`,
//! which is resolved inside `$D` ([`BuildEnv::resolve`]), never on the host.

use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use crate::build::{BuildEnv, GUEST_OUT};
use crate::info;
use crate::util::{self, find_files, is_real_dir, lexists, shell_quote, trim_os_arch};

const PATCHELF: &str = "/pkg/main/dev-util.patchelf.core/bin/patchelf";

/// The `PT_INTERP` of an ELF file: `Ok(None)` for an ELF without one (or not
/// an ELF at all).
pub fn elf_interpreter(path: &Path) -> std::io::Result<Option<String>> {
    let mut f = fs::File::open(path)?;
    let mut h = [0u8; 64];
    let n = f.read(&mut h)?;
    if n < 52 || &h[..4] != b"\x7fELF" {
        return Ok(None);
    }
    let is64 = h[4] == 2;
    let le = h[5] == 1;
    let u16_at = |b: &[u8], o: usize| {
        let a = [b[o], b[o + 1]];
        if le {
            u16::from_le_bytes(a)
        } else {
            u16::from_be_bytes(a)
        }
    };
    let u32_at = |b: &[u8], o: usize| {
        let a = [b[o], b[o + 1], b[o + 2], b[o + 3]];
        if le {
            u32::from_le_bytes(a)
        } else {
            u32::from_be_bytes(a)
        }
    };
    let u64_at = |b: &[u8], o: usize| {
        let mut a = [0u8; 8];
        a.copy_from_slice(&b[o..o + 8]);
        if le {
            u64::from_le_bytes(a)
        } else {
            u64::from_be_bytes(a)
        }
    };
    if is64 && n < 64 {
        return Ok(None);
    }
    let (phoff, phentsize, phnum) = if is64 {
        (u64_at(&h, 32), u16_at(&h, 54), u16_at(&h, 56))
    } else {
        (u64::from(u32_at(&h, 28)), u16_at(&h, 42), u16_at(&h, 44))
    };
    let mut ph = vec![0u8; usize::from(phentsize)];
    if ph.len() < if is64 { 56 } else { 32 } {
        return Ok(None);
    }
    for i in 0..u64::from(phnum) {
        f.seek(SeekFrom::Start(phoff + i * u64::from(phentsize)))?;
        if f.read_exact(&mut ph).is_err() {
            return Ok(None);
        }
        if u32_at(&ph, 0) != 3 {
            continue; // not PT_INTERP
        }
        let (off, size) = if is64 {
            (u64_at(&ph, 8), u64_at(&ph, 32))
        } else {
            (u64::from(u32_at(&ph, 4)), u64::from(u32_at(&ph, 16)))
        };
        if size > 4096 {
            return Ok(None);
        }
        let mut buf = vec![0u8; size as usize];
        f.seek(SeekFrom::Start(off))?;
        f.read_exact(&mut buf)?;
        let s = buf.split(|&b| b == 0).next().unwrap_or(&[]);
        return Ok(Some(String::from_utf8_lossy(s).into_owned()));
    }
    Ok(None)
}

/// Where an interpreter should point, `None` when it's fine as it is.
fn fixed_interpreter(interp: &str) -> Option<&'static str> {
    match interp {
        "/lib64/ld-linux-x86-64.so.2" => {
            Some("/pkg/main/sys-libs.glibc.libs.linux.amd64/lib64/ld-linux-x86-64.so.2")
        }
        "/lib/ld-linux.so.2" => Some("/pkg/main/sys-libs.glibc.libs.linux.386/lib/ld-linux.so.2"),
        "/lib/ld-linux-aarch64.so.1" => {
            Some("/pkg/main/sys-libs.glibc.libs.linux.arm64/lib/ld-linux-aarch64.so.1")
        }
        _ => None,
    }
}

impl BuildEnv<'_> {
    /// Host path of `p` (`/pkg/main/…`) in `$D`, not following symlinks.
    fn d(&self, p: &str) -> PathBuf {
        self.host(&self.dist).join(p.trim_start_matches('/'))
    }

    /// Host path `p` resolves to inside `$D`: symlinks followed, absolute
    /// targets taken relative to `$D`. `None` if it doesn't exist.
    pub fn resolve(&self, p: &str) -> Option<PathBuf> {
        let root = self.host(&self.dist);
        let mut todo: VecDeque<String> = p
            .split('/')
            .filter(|c| !c.is_empty())
            .map(String::from)
            .collect();
        let mut cur: Vec<String> = Vec::new();
        let mut hops = 0;
        while let Some(c) = todo.pop_front() {
            match c.as_str() {
                "." => continue,
                ".." => {
                    cur.pop();
                    continue;
                }
                _ => cur.push(c),
            }
            let hp = root.join(cur.join("/"));
            let md = fs::symlink_metadata(&hp).ok()?;
            if md.is_symlink() {
                hops += 1;
                if hops > 40 {
                    return None;
                }
                let t = fs::read_link(&hp).ok()?.to_string_lossy().into_owned();
                cur.pop();
                if t.starts_with('/') {
                    cur.clear();
                }
                for x in t.split('/').rev().filter(|c| !c.is_empty()) {
                    todo.push_front(x.to_string());
                }
            }
        }
        Some(root.join(cur.join("/")))
    }

    /// `p` in `$D` is a directory, symlinks followed.
    fn d_is_dir(&self, p: &str) -> bool {
        self.resolve(p).is_some_and(|h| is_real_dir(&h))
    }

    // ---- fixelf ---------------------------------------------------------

    pub fn fix_elf(&self) -> Result<(), String> {
        info!("Running fixelf...");
        let dist = self.host(&self.dist);
        let mut todo = Vec::new();
        util::walk(&dist, &mut |p, ft| {
            if !ft.is_file() {
                return;
            }
            let Ok(md) = fs::metadata(p) else { return };
            if md.permissions().mode() & 0o100 == 0 {
                return;
            }
            match elf_interpreter(p) {
                Ok(Some(interp)) => {
                    if let Some(to) = fixed_interpreter(&interp) {
                        let rel = p.strip_prefix(&dist).unwrap_or(p);
                        todo.push((format!("{}/{}", self.dist, rel.display()), to));
                    } else if !interp.starts_with("/pkg/main/") {
                        info!("Unknown interpreter: {interp} ({})", p.display());
                    }
                }
                Ok(None) => {}
                Err(e) => info!("fixelf: {}: {e}", p.display()),
            }
        });
        if todo.is_empty() {
            return Ok(());
        }
        let mut script = format!(
            "if [ ! -x {PATCHELF} ]; then echo 'WARNING: patchelf not found, skipping fixelf' >&2; exit 0; fi\nset -e\n"
        );
        for (f, to) in &todo {
            info!("FIXELF: patching {f}");
            script.push_str(&format!(
                "{PATCHELF} --set-interpreter {to} {}\n",
                shell_quote(f)
            ));
        }
        self.sh_in("/", &script)
    }

    // ---- organize -------------------------------------------------------

    pub fn organize(&self) -> Result<(), String> {
        self.org_move_lib()?;
        self.org_fix_multilib()?;
        self.org_move_etc()?;
        self.org_fix_dev()?;
        self.org_fix_doc()?;
        self.org_fix_udev()?;
        self.org_fix_fonts()?;
        self.org_link_dev()?;
        self.org_fix_python()
    }

    fn lib(&self) -> String {
        format!("lib{}", self.libsuffix)
    }

    fn org_move_lib(&self) -> Result<(), String> {
        info!("Fixing libs...");
        // no .la files: https://wiki.gentoo.org/wiki/Project:Quality_Assurance/Handling_Libtool_Archives
        let dist = self.host(&self.dist);
        for p in find_files(&dist, &["*.la"]) {
            info!("remove: $D/{}", p.display());
            let _ = fs::remove_file(dist.join(p));
        }
        for sub in ["lib", "lib32", "lib64"] {
            let src = format!("{}/{sub}", self.dir("core"));
            if is_real_dir(&self.d(&src)) {
                self.move_and_link_dir(&src, &format!("{}/{sub}", self.dir("libs")))?;
            }
        }
        Ok(())
    }

    fn org_fix_multilib(&self) -> Result<(), String> {
        if self.libsuffix.is_empty() {
            return Ok(());
        }
        let lib = self.lib();
        for typ in ["core", "libs", "dev"] {
            let base = self.d(&self.dir(typ));
            let (l, l64) = (base.join("lib"), base.join(&lib));
            if lexists(&l) && !lexists(&l64) {
                info!("rename {}/lib to {lib}", self.dir(typ));
                fs::rename(&l, &l64).map_err(|e| e.to_string())?;
                symlink(&lib, &l).map_err(|e| e.to_string())?;
            } else if is_real_dir(&l) && is_real_dir(&l64) {
                info!("merge {}/lib into {lib}", self.dir(typ));
                move_contents(&l, &l64)?;
                fs::remove_dir(&l).map_err(|e| format!("{}: {e}", l.display()))?;
            }
            if is_real_dir(&l64) && !lexists(&l) {
                symlink(&lib, &l).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// Link what the library directories hold from the dev package's (as
    /// `organize` does), for builds against it.
    fn org_link_dev(&self) -> Result<(), String> {
        let (libs, dev) = (self.dir("libs"), self.dir("dev"));
        let subs: &[&str] = if self.libsuffix.is_empty() {
            &["lib"]
        } else {
            &["lib64", "lib32"]
        };
        for sub in subs {
            let src = self.d(&format!("{libs}/{sub}"));
            if !is_real_dir(&src) {
                continue;
            }
            let tgt = self.d(&format!("{dev}/{sub}"));
            fs::create_dir_all(&tgt).map_err(|e| format!("{}: {e}", tgt.display()))?;
            if *sub == "lib64" && !lexists(&self.d(&format!("{dev}/lib"))) {
                symlink("lib64", self.d(&format!("{dev}/lib"))).map_err(|e| e.to_string())?;
            }
            let mut names: Vec<_> = fs::read_dir(&src)
                .map_err(|e| e.to_string())?
                .flatten()
                .map(|e| e.file_name())
                .collect();
            names.sort();
            for n in names {
                if !lexists(&tgt.join(&n)) {
                    let to = format!("{libs}/{sub}/{}", n.to_string_lossy());
                    symlink(&to, tgt.join(&n)).map_err(|e| e.to_string())?;
                }
            }
        }
        Ok(())
    }

    fn org_move_etc(&self) -> Result<(), String> {
        let etc = self.d("/etc");
        if !is_real_dir(&etc) {
            return Ok(());
        }
        let tgt = self.d(&format!("{}/etc", self.dir("core")));
        if lexists(&tgt) {
            move_contents(&etc, &tgt)?;
            fs::remove_dir(&etc).map_err(|e| e.to_string())
        } else {
            fs::create_dir_all(self.d(&self.dir("core"))).map_err(|e| e.to_string())?;
            fs::rename(&etc, &tgt).map_err(|e| e.to_string())
        }
    }

    fn org_fix_dev(&self) -> Result<(), String> {
        info!("Running fixdev (moving development files like pkgconfig and cmake)...");
        let (core, libs, dev, lib) = (
            self.dir("core"),
            self.dir("libs"),
            self.dir("dev"),
            self.lib(),
        );
        for sub in ["pkgconfig", "cmake"] {
            let p = format!("{libs}/{lib}/{sub}");
            if self.d_is_dir(&p) && is_real_dir(&self.d(&p)) {
                self.move_and_link_dir(&p, &format!("{dev}/{sub}"))?;
            }
            let p = format!("{core}/share/{sub}");
            if self.d_is_dir(&p) && is_real_dir(&self.d(&p)) {
                self.move_and_link_dir(&p, &format!("{dev}/{sub}"))?;
            }
        }
        let p = format!("{core}/include");
        if is_real_dir(&self.d(&p)) {
            self.move_and_link_dir(&p, &format!("{dev}/include"))?;
        }
        let libdir = format!("{libs}/{lib}");
        if let Some(h) = self.resolve(&libdir).filter(|h| is_real_dir(h)) {
            for f in find_files(&h, &["*.a"]) {
                let f = f.display().to_string();
                self.move_and_link_file(&format!("{libdir}/{f}"), &format!("{dev}/{lib}/{f}"))?;
            }
        }
        // deterministic archives
        let devh = self.d(&dev);
        let list = find_files(&devh, &["*.a"]);
        if !list.is_empty() {
            let mut script = String::new();
            for f in list {
                script.push_str(&format!(
                    "objcopy --enable-deterministic-archives {}\n",
                    shell_quote(&format!("{}{dev}/{}", self.dist, f.display()))
                ));
            }
            self.sh_in("/", &script)?;
        }
        Ok(())
    }

    fn org_fix_doc(&self) -> Result<(), String> {
        let (core, doc) = (self.dir("core"), self.dir("doc"));
        for sub in ["man", "info"] {
            for src in [format!("{core}/{sub}"), format!("{core}/share/{sub}")] {
                if is_real_dir(&self.d(&src)) {
                    self.move_and_link_dir(&src, &format!("{doc}/{sub}"))?;
                }
            }
        }
        Ok(())
    }

    fn org_fix_udev(&self) -> Result<(), String> {
        let (core, libs) = (self.dir("core"), self.dir("libs"));
        let udev = self.d("/lib/udev");
        if is_real_dir(&udev) {
            // badly installed udev rules
            fs::create_dir_all(self.d(&core)).map_err(|e| e.to_string())?;
            fs::rename(&udev, self.d(&format!("{core}/udev"))).map_err(|e| e.to_string())?;
            let _ = fs::remove_dir(self.d("/lib"));
        }
        let p = format!("{libs}/{}/udev", self.lib());
        if is_real_dir(&self.d(&p)) {
            self.move_and_link_dir(&p, &format!("{core}/udev"))?;
        }
        Ok(())
    }

    fn org_fix_fonts(&self) -> Result<(), String> {
        // fonts are often installed in /pkg/main/media-fonts.font-util.core*
        if self.pkg.full_name == "media-fonts/font-util" {
            return Ok(());
        }
        let main = self.d("/pkg/main");
        let Ok(rd) = fs::read_dir(&main) else {
            return Ok(());
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("media-fonts.font-util.core") {
                continue;
            }
            let fonts = main.join(&name).join("share/fonts");
            if !is_real_dir(&fonts) {
                continue;
            }
            let tgt = self.d(&self.dir("fonts"));
            fs::create_dir_all(&tgt).map_err(|e| e.to_string())?;
            move_contents(&fonts, &tgt)?;
        }
        Ok(())
    }

    fn org_fix_python(&self) -> Result<(), String> {
        if self.pkg.full_name == "dev-lang/python" {
            return Ok(());
        }
        let libdir = format!("{}/{}", self.dir("libs"), self.lib());
        let Some(h) = self.resolve(&libdir) else {
            return Ok(());
        };
        let Ok(rd) = fs::read_dir(&h) else {
            return Ok(());
        };
        let mut subs: Vec<String> = rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("python"))
            .collect();
        subs.sort();
        for sub in subs {
            // this belongs in a python module package: which python is it?
            let prefix = sub.trim_start_matches("python");
            let link = self.capture(
                "/",
                &format!(
                    "readlink /pkg/main/dev-lang.python.core.{}",
                    shell_quote(prefix)
                ),
            )?;
            let link = link.trim();
            if link.is_empty() {
                return Err(format!("no python {prefix} to file {sub} under"));
            }
            let ver = link.rsplit('/').next().unwrap_or(link);
            let ver = trim_os_arch(ver.trim_start_matches("dev-lang.python.core."));
            let modd = format!("{}.py{ver}", self.dir("mod"));
            fs::create_dir_all(self.d(&format!("{modd}/lib"))).map_err(|e| e.to_string())?;
            self.move_and_link_dir(&format!("{libdir}/{sub}"), &format!("{modd}/lib/{sub}"))?;
        }
        Ok(())
    }

    /// Move directory `src`'s contents to `dst` (merging), and make `src` a
    /// symlink to `dst`. Both are `/pkg/main/…` paths.
    fn move_and_link_dir(&self, src: &str, dst: &str) -> Result<(), String> {
        info!("Move & link {src} to {dst}");
        let (hs, hd) = (self.d(src), self.d(dst));
        fs::create_dir_all(&hd).map_err(|e| format!("{}: {e}", hd.display()))?;
        move_contents(&hs, &hd)?;
        fs::remove_dir(&hs).map_err(|e| format!("{}: {e}", hs.display()))?;
        symlink(dst, &hs).map_err(|e| format!("{}: {e}", hs.display()))
    }

    fn move_and_link_file(&self, src: &str, dst: &str) -> Result<(), String> {
        info!("Move & link {src} to {dst}");
        let (hs, hd) = (self.d(src), self.d(dst));
        if let Some(parent) = hd.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::rename(&hs, &hd).map_err(|e| format!("{}: {e}", hs.display()))?;
        symlink(dst, &hs).map_err(|e| format!("{}: {e}", hs.display()))
    }

    // ---- archive --------------------------------------------------------

    /// Make the `.squashfs` packages; returns their host paths.
    pub fn archive(&self) -> Result<Vec<PathBuf>, String> {
        let info_file = self.pkg.dir.join("azusa.yaml");
        let tgt = self.d(&self.dir("core"));
        // into the core package, when there is one (as `archive` does)
        if info_file.is_file() && is_real_dir(&tgt) {
            fs::copy(&info_file, tgt.join("azusa.yaml"))
                .map_err(|e| format!("failed to copy azusa.yaml: {e}"))?;
        }

        // suid files are worth a warning
        util::walk(&self.host(&self.dist), &mut |p, ft| {
            if ft.is_file() && fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o6000 != 0) {
                info!(
                    "WARNING: package contains a suid/sgid file: {}",
                    p.display()
                );
            }
        });

        if self.i.has_option("skip_symlinks") {
            // keep the packages out of azusa.symlinks, as skipsymlinks
            for e in fs::read_dir(self.d("/pkg/main"))
                .into_iter()
                .flatten()
                .flatten()
            {
                info!(
                    "Marking {} as excluded from global symlinks",
                    e.file_name().to_string_lossy()
                );
                fs::write(e.path().join(".skipsymlinks"), b"").map_err(|e| e.to_string())?;
            }
        }

        let libs = self.dir("libs");
        let mut conf: Vec<String> = Vec::new();
        for sub in ["lib64", "lib32", "lib"] {
            let dir = format!("{libs}/{sub}");
            if is_real_dir(&self.d(&dir)) {
                conf.push(format!("{dir}\n"));
                if is_real_dir(&self.d(&format!("{dir}/{}", self.chost))) {
                    conf.push(format!("{dir}/{}\n", self.chost));
                }
            }
        }
        if !conf.is_empty() {
            fs::write(self.d(&format!("{libs}/.ld.so.conf")), conf.concat())
                .map_err(|e| format!("while creating .ld.so.conf: {e}"))?;
            self.run(&[
                "/pkg/main/sys-libs.glibc.core/sbin/ldconfig",
                "--format=new",
                "-r",
                &self.dist,
                "-C",
                &format!("{libs}/.ld.so.cache"),
                "-f",
                &format!("{libs}/.ld.so.conf"),
            ])
            .map_err(|e| format!("while running ldconfig: {e}"))?;
        }

        let main = self.d("/pkg/main");
        let mut subs: Vec<String> = fs::read_dir(&main)
            .map_err(|e| {
                format!(
                    "{}: {e} (did the install put anything in $D/pkg/main?)",
                    main.display()
                )
            })?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        subs.sort();
        let mut out = Vec::new();
        for sub in subs {
            let squash = format!(
                "{GUEST_OUT}/{}.squashfs",
                package_name(&sub, &self.os, &self.arch)
            );
            // files are root's as the guest sees them (see OwnerMap)
            self.run(&[
                "mksquashfs",
                &format!("{}/pkg/main/{sub}", self.dist),
                &squash,
                "-all-root",
                "-nopad",
                "-noappend",
            ])
            .map_err(|e| format!("while running mksquashfs: {e}"))?;
            let host = self.host(&squash);
            publish_unsigned(&host);
            out.push(host);
        }
        Ok(out)
    }

    /// Install what was just archived into the sandbox's `/pkg/main`, as the
    /// apkg daemon loading `/var/lib/apkg/unsigned` would.
    pub fn load_archive(&self) -> Result<(), String> {
        let main = self.d("/pkg/main");
        let upper = self.vm.pkg_main_upper();
        for e in fs::read_dir(&main).map_err(|e| e.to_string())?.flatten() {
            info!("Loading {} into /pkg/main", e.file_name().to_string_lossy());
            let tgt = upper.join(e.file_name());
            let _ = util::remove_all(&tgt);
            copy_tree(&e.path(), &tgt).map_err(|err| format!("{}: {err}", e.path().display()))?;
        }
        Ok(())
    }
}

/// The package file name of `$D/pkg/main/{sub}`: `sub`, with `.os.arch`
/// added when it doesn't end with an OS and arch already (as `squash`
/// does, for `….mod.1.0.perl5.40.0` directories).
fn package_name(sub: &str, os: &str, arch: &str) -> String {
    let mut parts = sub.rsplit('.');
    let (a, o) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if ["any", "linux"].contains(&o) && ["amd64", "386", "arm", "arm64", "any"].contains(&a) {
        sub.to_string()
    } else {
        format!("{sub}.{os}.{arch}")
    }
}

/// When running as root, copy a package to `/var/lib/apkg/unsigned` for the
/// local apkg daemon to pick up.
pub fn publish_unsigned(squash: &Path) {
    use std::os::unix::fs::MetadataExt;
    let dir = Path::new("/var/lib/apkg/unsigned");
    if fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0)
        && dir.is_dir()
        && let Some(name) = squash.file_name()
        && let Err(e) = fs::copy(squash, dir.join(name))
    {
        info!(
            "failed to copy {} to {}: {e}",
            squash.display(),
            dir.display()
        );
    }
}

/// Move everything in `src` into `dst`, merging directories that exist in
/// both.
fn move_contents(src: &Path, dst: &Path) -> Result<(), String> {
    for e in fs::read_dir(src)
        .map_err(|e| format!("{}: {e}", src.display()))?
        .flatten()
    {
        let to = dst.join(e.file_name());
        if is_real_dir(&e.path()) && is_real_dir(&to) {
            move_contents(&e.path(), &to)?;
            fs::remove_dir(e.path()).map_err(|err| err.to_string())?;
        } else {
            fs::rename(e.path(), &to).map_err(|err| format!("{}: {err}", e.path().display()))?;
        }
    }
    Ok(())
}

/// Copy a tree, symlinks as symlinks, modes kept.
fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    let md = fs::symlink_metadata(src)?;
    if md.is_symlink() {
        symlink(fs::read_link(src)?, dst)
    } else if md.is_dir() {
        fs::create_dir_all(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
        fs::set_permissions(dst, md.permissions())
    } else {
        fs::copy(src, dst).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_interpreter_of_an_elf() {
        // whatever runs this test is a dynamic executable
        let exe = std::env::current_exe().unwrap();
        let interp = elf_interpreter(&exe).unwrap();
        assert!(interp.is_some_and(|i| i.contains("ld-")), "{exe:?}");
        let txt = std::env::temp_dir().join(format!("apkg-build-elf-{}", std::process::id()));
        fs::write(
            &txt,
            b"#!/bin/sh\necho not an elf, but long enough to have a header....\n",
        )
        .unwrap();
        assert_eq!(elf_interpreter(&txt).unwrap(), None);
        fs::remove_file(&txt).unwrap();
    }

    #[test]
    fn package_names() {
        assert_eq!(
            package_name("a.b.core.1.0.linux.amd64", "linux", "amd64"),
            "a.b.core.1.0.linux.amd64"
        );
        assert_eq!(
            package_name("a.b.mod.1.0.perl5.40.0", "linux", "386"),
            "a.b.mod.1.0.perl5.40.0.linux.386"
        );
        assert_eq!(
            package_name("a.b.core.1.any.any", "linux", "amd64"),
            "a.b.core.1.any.any"
        );
    }

    #[test]
    fn interpreters_to_fix() {
        assert!(fixed_interpreter("/lib64/ld-linux-x86-64.so.2").is_some());
        assert!(
            fixed_interpreter(
                "/pkg/main/sys-libs.glibc.libs.linux.amd64/lib64/ld-linux-x86-64.so.2"
            )
            .is_none()
        );
    }
}
