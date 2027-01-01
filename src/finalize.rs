//! After `make install`: fix ELF interpreters, organize the install into
//! sub-packages (core, libs, dev, doc, fonts, mod), and archive each as a
//! SquashFS package.
//!
//! The install directory (`$D`) is in the build's image, and the file
//! shuffling happens through the image. Tools run in the guest, except
//! for cross-CPU bootstrap compression. Symlinks in `$D` point
//! to `/pkg/main/…`, which is resolved inside `$D` ([`BuildEnv::resolve`]).

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::Path;

use crate::build::{BuildEnv, GUEST_OUT};
use crate::image::{Image, Kind};
use crate::info;
use crate::recipe::{Instructions, Package};
use crate::util::{shell_quote, trim_os_arch};

const PATCHELF: &str = "/pkg/main/dev-util.patchelf.core/bin/patchelf";

/// The `PT_INTERP` of an ELF file, read with `read_at` (offset and buffer;
/// bytes read, short only at the end): `Ok(None)` for an ELF without one
/// (or not an ELF at all).
pub fn elf_interpreter(
    read_at: &mut dyn FnMut(u64, &mut [u8]) -> io::Result<usize>,
) -> io::Result<Option<String>> {
    let mut h = [0u8; 64];
    let n = read_at(0, &mut h)?;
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
        if read_at(phoff + i * u64::from(phentsize), &mut ph)? != ph.len() {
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
        if read_at(off, &mut buf)? != buf.len() {
            return Ok(None);
        }
        let s = buf.split(|&b| b == 0).next().unwrap_or(&[]);
        return Ok(Some(String::from_utf8_lossy(s).into_owned()));
    }
    Ok(None)
}

/// Where an interpreter should point, `None` when it's fine as it is.
fn fixed_interpreter(interp: &str, port: &crate::Port) -> Option<String> {
    let (dir, loader) = interp.rsplit_once('/')?;
    let target = crate::vm::TARGETS
        .iter()
        .find(|t| t.loader == loader && dir.strip_prefix("/lib") == Some(t.libsuffix))?;
    // Keep the selected port's package namespace when rewriting its ABI.
    // Multilib packages may also contain a different, known loader.
    let platform = if target.name == port.abi.name {
        &port.platform
    } else {
        target.platform
    };
    Some(format!("/pkg/main/sys-libs.glibc.libs.{platform}{interp}"))
}

impl BuildEnv<'_> {
    /// The image's path of `p` (`/pkg/main/…`) in `$D`, not following
    /// symlinks.
    fn d(&self, p: &str) -> String {
        format!(
            "{}/{}",
            self.img_path(&self.dist),
            p.trim_start_matches('/')
        )
    }

    /// `p` in `$D` is a directory, not a symlink to one.
    fn d_real_dir(&self, p: &str) -> bool {
        self.img().is_dir(&self.d(p))
    }

    /// The image's path `p` resolves to inside `$D`: symlinks followed,
    /// absolute targets taken relative to `$D`. `None` if it doesn't exist.
    pub fn resolve(&self, p: &str) -> Option<String> {
        let img = self.img();
        let root = self.img_path(&self.dist);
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
            let hp = format!("{root}/{}", cur.join("/"));
            let md = img.lstat(&hp)?;
            if md.is_symlink() {
                hops += 1;
                if hops > 40 {
                    return None;
                }
                let t = img.readlink(&hp).ok()?;
                cur.pop();
                if t.starts_with('/') {
                    cur.clear();
                }
                for x in t.split('/').rev().filter(|c| !c.is_empty()) {
                    todo.push_front(x.to_string());
                }
            }
        }
        Some(format!("{root}/{}", cur.join("/")))
    }

    /// `p` in `$D` is a directory, symlinks followed.
    fn d_is_dir(&self, p: &str) -> bool {
        self.resolve(p).is_some_and(|h| self.img().is_dir(&h))
    }

    // ---- fixelf ---------------------------------------------------------

    pub fn fix_elf(&self) -> Result<(), String> {
        info!("Running fixelf...");
        let img = self.img();
        let dist = self.img_path(&self.dist);
        let port = self.settings.resolve()?;
        let mut todo = Vec::new();
        img.walk(&dist, &mut |rel, kind| {
            if kind != Kind::File {
                return;
            }
            let p = format!("{dist}/{rel}");
            if img.lstat(&p).is_none_or(|m| m.mode & 0o100 == 0) {
                return;
            }
            match elf_interpreter(&mut |off, buf| img.read_at(&p, off, buf)) {
                Ok(Some(interp)) => {
                    if let Some(to) = fixed_interpreter(&interp, &port) {
                        todo.push((format!("{}/{rel}", self.dist), to));
                    } else if !interp.starts_with("/pkg/main/") {
                        info!("Unknown interpreter: {interp} ($D/{rel})");
                    }
                }
                Ok(None) => {}
                Err(e) => info!("fixelf: $D/{rel}: {e}"),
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
        let img = self.img();
        let dist = self.img_path(&self.dist);
        if !self.i.has_option("keep_la_files") && self.var("KEEP_LA_FILES").is_empty() {
            for p in img.find_files(&dist, &["*.la"]) {
                info!("remove: $D/{p}");
                img.remove(&format!("{dist}/{p}"))
                    .map_err(|e| format!("$D/{p}: {e}"))?;
            }
        }
        for sub in ["lib", "lib32", "lib64"] {
            let src = format!("{}/{sub}", self.dir("core"));
            if self.d_real_dir(&src) {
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
        let img = self.img();
        for typ in ["core", "libs", "dev"] {
            let base = self.d(&self.dir(typ));
            let (l, l64) = (format!("{base}/lib"), format!("{base}/{lib}"));
            if img.exists(&l) && !img.exists(&l64) {
                info!("rename {}/lib to {lib}", self.dir(typ));
                img.rename(&l, &l64).map_err(|e| e.to_string())?;
                img.symlink(&lib, &l).map_err(|e| e.to_string())?;
            } else if img.is_dir(&l) && img.is_dir(&l64) {
                info!("merge {}/lib into {lib}", self.dir(typ));
                move_contents(img, &l, &l64)?;
                img.remove(&l).map_err(|e| format!("{l}: {e}"))?;
            }
            if img.is_dir(&l64) && !img.exists(&l) {
                img.symlink(&lib, &l).map_err(|e| e.to_string())?;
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
        let img = self.img();
        for sub in subs {
            let src = self.d(&format!("{libs}/{sub}"));
            if !img.is_dir(&src) {
                continue;
            }
            let tgt = self.d(&format!("{dev}/{sub}"));
            img.mkdir_all(&tgt, 0o755)
                .map_err(|e| format!("{tgt}: {e}"))?;
            let dev_lib = self.d(&format!("{dev}/lib"));
            if *sub == "lib64" && !img.exists(&dev_lib) {
                img.symlink("lib64", &dev_lib).map_err(|e| e.to_string())?;
            }
            for (n, _) in img.read_dir(&src).map_err(|e| e.to_string())? {
                let link = format!("{tgt}/{n}");
                if !img.exists(&link) {
                    let to = format!("{libs}/{sub}/{n}");
                    img.symlink(&to, &link).map_err(|e| e.to_string())?;
                }
            }
        }
        Ok(())
    }

    fn org_move_etc(&self) -> Result<(), String> {
        let img = self.img();
        let etc = self.d("/etc");
        if !img.is_dir(&etc) {
            return Ok(());
        }
        let tgt = self.d(&format!("{}/etc", self.dir("core")));
        if img.exists(&tgt) {
            move_contents(img, &etc, &tgt)?;
            img.remove(&etc).map_err(|e| e.to_string())
        } else {
            img.mkdir_all(&self.d(&self.dir("core")), 0o755)
                .map_err(|e| e.to_string())?;
            img.rename(&etc, &tgt).map_err(|e| e.to_string())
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
            if self.d_is_dir(&p) && self.d_real_dir(&p) {
                self.move_and_link_dir(&p, &format!("{dev}/{sub}"))?;
            }
            let p = format!("{core}/share/{sub}");
            if self.d_is_dir(&p) && self.d_real_dir(&p) {
                self.move_and_link_dir(&p, &format!("{dev}/{sub}"))?;
            }
        }
        let p = format!("{core}/include");
        if self.d_real_dir(&p) {
            self.move_and_link_dir(&p, &format!("{dev}/include"))?;
        }
        let img = self.img();
        let libdir = format!("{libs}/{lib}");
        if let Some(h) = self.resolve(&libdir).filter(|h| img.is_dir(h)) {
            for f in img.find_files(&h, &["*.a"]) {
                self.move_and_link_file(&format!("{libdir}/{f}"), &format!("{dev}/{lib}/{f}"))?;
            }
        }
        // deterministic archives
        let list = img.find_files(&self.d(&dev), &["*.a"]);
        if !list.is_empty() {
            let mut script = String::new();
            for f in list {
                script.push_str(&format!(
                    "objcopy --enable-deterministic-archives {}\n",
                    shell_quote(&format!("{}{dev}/{f}", self.dist))
                ));
            }
            self.sh_in("/", &script)?;
        }
        Ok(())
    }

    fn org_fix_doc(&self) -> Result<(), String> {
        let (core, doc) = (self.dir("core"), self.dir("doc"));
        for sub in ["man", "info", "doc"] {
            for src in [format!("{core}/{sub}"), format!("{core}/share/{sub}")] {
                if self.d_real_dir(&src) {
                    self.move_and_link_dir(&src, &format!("{doc}/{sub}"))?;
                }
            }
        }
        Ok(())
    }

    fn org_fix_udev(&self) -> Result<(), String> {
        let (core, libs) = (self.dir("core"), self.dir("libs"));
        let img = self.img();
        let udev = self.d("/lib/udev");
        if img.is_dir(&udev) {
            // badly installed udev rules
            img.mkdir_all(&self.d(&core), 0o755)
                .map_err(|e| e.to_string())?;
            img.rename(&udev, &self.d(&format!("{core}/udev")))
                .map_err(|e| e.to_string())?;
            let _ = img.remove(&self.d("/lib"));
        }
        let p = format!("{libs}/{}/udev", self.lib());
        if self.d_real_dir(&p) {
            self.move_and_link_dir(&p, &format!("{core}/udev"))?;
        }
        Ok(())
    }

    fn org_fix_fonts(&self) -> Result<(), String> {
        // fonts are often installed in /pkg/main/media-fonts.font-util.core*
        if self.pkg.full_name == "media-fonts/font-util" {
            return Ok(());
        }
        let own = format!("{}/share/fonts", self.dir("core"));
        if self.d_real_dir(&own) {
            self.move_and_link_dir(&own, &self.dir("fonts"))?;
        }
        let img = self.img();
        let main = self.d("/pkg/main");
        let Ok(rd) = img.read_dir(&main) else {
            return Ok(());
        };
        for (name, _) in rd {
            if name != "media-fonts.font-util.core"
                && !name.starts_with("media-fonts.font-util.core.")
            {
                continue;
            }
            let fonts = format!("{main}/{name}/share/fonts");
            if !img.is_dir(&fonts) {
                continue;
            }
            let tgt = self.d(&self.dir("fonts"));
            img.mkdir_all(&tgt, 0o755).map_err(|e| e.to_string())?;
            move_contents(img, &fonts, &tgt)?;
            // Remove only the empty scaffolding left by font-util. Any
            // additional payload must remain visible to strict selection.
            for dir in [
                fonts,
                format!("{main}/{name}/share"),
                format!("{main}/{name}"),
            ] {
                if !img
                    .read_dir(&dir)
                    .map_err(|e| format!("{dir}: {e}"))?
                    .is_empty()
                {
                    break;
                }
                img.remove(&dir).map_err(|e| format!("{dir}: {e}"))?;
            }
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
        let Ok(rd) = self.img().read_dir(&h) else {
            return Ok(());
        };
        let subs: Vec<String> = rd
            .into_iter()
            .filter(|(_, kind)| *kind == Kind::Dir)
            .map(|(n, _)| n)
            .filter(|n| {
                n.strip_prefix("python")
                    .is_some_and(|v| v.starts_with(|c: char| c.is_ascii_digit()))
            })
            .collect();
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
            // Match pythonsetup's layout. The runtime is part of the
            // package version, before the single platform suffix.
            let modd = format!(
                "/pkg/main/{}.{}.mod.{}.py{ver}.{}.{}",
                self.pkg.category(),
                self.pkg.name(),
                self.version,
                self.os,
                self.arch
            );
            self.img()
                .mkdir_all(&self.d(&format!("{modd}/lib")), 0o755)
                .map_err(|e| e.to_string())?;
            self.move_and_link_dir(&format!("{libdir}/{sub}"), &format!("{modd}/lib/{sub}"))?;
        }
        Ok(())
    }

    /// Move directory `src`'s contents to `dst` (merging), and make `src` a
    /// symlink to `dst`. Both are `/pkg/main/…` paths.
    fn move_and_link_dir(&self, src: &str, dst: &str) -> Result<(), String> {
        info!("Move & link {src} to {dst}");
        let img = self.img();
        let (hs, hd) = (self.d(src), self.d(dst));
        img.mkdir_all(&hd, 0o755)
            .map_err(|e| format!("{hd}: {e}"))?;
        move_contents(img, &hs, &hd)?;
        img.remove(&hs).map_err(|e| format!("{hs}: {e}"))?;
        img.symlink(dst, &hs).map_err(|e| format!("{hs}: {e}"))
    }

    fn move_and_link_file(&self, src: &str, dst: &str) -> Result<(), String> {
        info!("Move & link {src} to {dst}");
        let img = self.img();
        let (hs, hd) = (self.d(src), self.d(dst));
        if let Some((parent, _)) = hd.rsplit_once('/') {
            img.mkdir_all(parent, 0o755).map_err(|e| e.to_string())?;
        }
        img.rename(&hs, &hd).map_err(|e| format!("{hs}: {e}"))?;
        img.symlink(dst, &hs).map_err(|e| format!("{hs}: {e}"))
    }

    // ---- archive --------------------------------------------------------

    fn staged_packages(&self) -> Result<Vec<String>, String> {
        let optional =
            self.settings.allow_empty && self.i.outputs.is_empty() && !self.i.archive_load;
        let path = self.d("/pkg/main");
        let files = unclaimed_files(self.img(), &self.img_path(&self.dist))?;
        if !files.is_empty() {
            let msg = format!("unpackaged files outside $D/pkg/main: {}", files.join(", "));
            if self.settings.strict || optional {
                return Err(msg);
            }
            info!("WARNING: {msg}");
        }
        let entries = match self.img().read_dir(&path) {
            Ok(entries) if optional && entries.is_empty() => return Ok(Vec::new()),
            Ok(entries) => entries,
            Err(e) if optional && e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(format!(
                    "$D/pkg/main: {e} (did the install put anything there?)"
                ));
            }
        };
        select_staged_packages(
            self.pkg,
            &self.i,
            entries,
            self.settings.strict,
            &self.version,
            &self.os,
            &self.arch,
        )
    }

    /// Make the `.squashfs` packages; returns their paths in the image.
    pub fn archive(&self) -> Result<Vec<String>, String> {
        let img = self.img();
        let subs = self.staged_packages()?;
        if subs.is_empty() {
            return Ok(Vec::new());
        }
        let info_file = self.pkg.dir.join("azusa.yaml");
        let tgt = self.d(&self.dir("core"));
        // into the core package, when there is one (as `archive` does)
        if info_file.is_file() && img.is_dir(&tgt) {
            img.copy_in(&info_file, &format!("{tgt}/azusa.yaml"))
                .map_err(|e| format!("failed to copy azusa.yaml: {e}"))?;
        }

        // suid files are worth a warning
        let dist = self.img_path(&self.dist);
        img.walk(&dist, &mut |rel, kind| {
            if kind == Kind::File
                && img
                    .lstat(&format!("{dist}/{rel}"))
                    .is_some_and(|m| m.mode & 0o6000 != 0)
            {
                info!("WARNING: package contains a suid/sgid file: $D/{rel}");
            }
        });

        if self.i.has_option("skip_symlinks") || !self.var("SKIPSYMLINKS").is_empty() {
            // keep the packages out of azusa.symlinks, as skipsymlinks
            let main = self.d("/pkg/main");
            for name in &subs {
                info!("Marking {name} as excluded from global symlinks");
                img.write(&format!("{main}/{name}/.skipsymlinks"), b"", 0o644)
                    .map_err(|e| e.to_string())?;
            }
        }

        let libs = self.dir("libs");
        let mut conf: Vec<String> = Vec::new();
        for sub in ["lib64", "lib32", "lib"] {
            let dir = format!("{libs}/{sub}");
            if self.d_real_dir(&dir) {
                conf.push(format!("{dir}\n"));
                if self.d_real_dir(&format!("{dir}/{}", self.chost)) {
                    conf.push(format!("{dir}/{}\n", self.chost));
                }
            }
        }
        if !conf.is_empty() {
            img.write(
                &self.d(&format!("{libs}/.ld.so.conf")),
                conf.concat().as_bytes(),
                0o644,
            )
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

        let native_packing = (self.settings.bootstrap.is_some() || self.settings.unsigned_root)
            && self.settings.resolve()?.abi.cross_cpu();
        let mut out = Vec::new();
        for sub in subs {
            let squash = format!(
                "{GUEST_OUT}/{}.squashfs",
                package_name(&sub, &self.os, &self.arch)
            );
            let path = self.img_path(&squash);
            if out.contains(&path) {
                return Err(format!("multiple staged directories produce {squash}"));
            }
            // files are root's as the guest sees them (see OwnerMap)
            let source = format!("{}/pkg/main/{sub}", self.dist);
            if native_packing {
                let epoch = self
                    .vars
                    .get("SOURCE_DATE_EPOCH")
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(u64::MAX);
                info!("Packaging {sub} with fstool");
                img.squash(&self.img_path(&source), &path, epoch)
                    .map_err(|e| format!("packing {sub}: {e}"))?;
            } else {
                self.run(&[
                    "mksquashfs",
                    &source,
                    &squash,
                    "-all-root",
                    "-nopad",
                    "-noappend",
                ])
                .map_err(|e| format!("while running mksquashfs: {e}"))?;
            }
            out.push(path);
        }
        Ok(out)
    }
}

/// Search only outside the package tree. Empty installation prefixes left
/// after moving files are harmless. Do not follow symlinks. Show multiple
/// problems per build, but bound the work if a whole prefix was misplaced.
fn unclaimed_files(img: &Image, dist: &str) -> Result<Vec<String>, String> {
    let mut files = Vec::new();
    let mut stack = vec![String::new()];
    while let Some(prefix) = stack.pop() {
        let dir = format!("{dist}/{prefix}");
        for (name, kind) in img
            .read_dir(&dir)
            .map_err(|e| format!("$D/{prefix}: {e}"))?
        {
            let rel = format!("{prefix}{name}");
            if kind != Kind::Dir {
                if files.len() == 16 {
                    files.push("more files omitted".into());
                    return Ok(files);
                }
                files.push(format!("$D/{rel}"));
            } else if rel != "pkg/main" {
                stack.push(format!("{rel}/"));
            }
        }
    }
    Ok(files)
}

/// Check the complete output set before creating or loading any archives.
/// A declaration describes subpackage IDs, so multiple Python or Perl
/// runtime variants of the same module all satisfy one `mod` declaration.
fn select_staged_packages(
    pkg: &Package,
    instructions: &Instructions,
    entries: Vec<(String, Kind)>,
    strict: bool,
    version: &str,
    os: &str,
    arch: &str,
) -> Result<Vec<String>, String> {
    let packages = select_packages(pkg, entries, Kind::Dir, strict)?;
    instructions
        .validate_outputs(strict)
        .map_err(|e| format!("{}: {e}", pkg.full_name))?;
    if instructions.outputs.is_empty() {
        return Ok(packages);
    }

    let prefix = format!("{}.{}.", pkg.category(), pkg.name());
    let platform = format!(".{os}.{arch}");
    let mut produced = std::collections::HashSet::new();
    let mut required = std::collections::BTreeSet::new();
    let perl = instructions.engine == "perl";
    let runtime_output = |id: &str| id == "mod" || (perl && id == "doc");
    let tag = if perl { "perl" } else { "py" };
    for runtime in &instructions.runtimes {
        for id in instructions.outputs.iter().filter(|id| runtime_output(id)) {
            required.insert(format!("{id}.{tag}{runtime}"));
        }
    }
    for name in &packages {
        let Some((id, _)) = name.strip_prefix(&prefix).and_then(|s| s.split_once('.')) else {
            return Err(format!("{}: invalid package output {name}", pkg.full_name));
        };
        if !instructions.outputs.iter().any(|declared| declared == id) {
            return Err(format!(
                "{}: undeclared package output {name}",
                pkg.full_name
            ));
        }
        let pinned = !instructions.runtimes.is_empty() && runtime_output(id);
        if strict || pinned {
            let full = package_name(name, os, arch);
            let expected = format!("{prefix}{id}.{version}");
            let Some(rest) = full
                .strip_suffix(&platform)
                .and_then(|bare| bare.strip_prefix(&expected))
                .filter(|rest| rest.is_empty() || runtime_variant(id, rest, &platform))
            else {
                return Err(format!(
                    "{}: unexpected package output {name} (expected version {version} on {os}.{arch})",
                    pkg.full_name
                ));
            };
            if pinned {
                let runtime = rest.strip_prefix(&platform).unwrap_or(rest);
                if !required.remove(&format!("{id}{runtime}")) {
                    return Err(format!(
                        "{}: unexpected runtime output {name}",
                        pkg.full_name
                    ));
                }
            }
        }
        produced.insert(id);
    }
    if !required.is_empty() {
        return Err(format!(
            "{}: missing runtime outputs: {}",
            pkg.full_name,
            required.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    for id in &instructions.outputs {
        if !produced.contains(id.as_str()) {
            return Err(format!(
                "{}: missing declared package output {id}",
                pkg.full_name
            ));
        }
    }
    Ok(packages)
}

// Keep support for older helpers appending a Python version to .mod.$PVRF.
// Perl's Makefile.PL helper versions its documentation alongside modules.
pub(crate) fn runtime_variant(id: &str, rest: &str, platform: &str) -> bool {
    let suffix = rest.strip_prefix(platform).unwrap_or(rest);
    if id != "mod" && !(id == "doc" && suffix.starts_with(".perl")) {
        return false;
    }
    suffix
        .strip_prefix(".py")
        .or_else(|| suffix.strip_prefix(".perl"))
        .is_some_and(|runtime| {
            runtime
                .split('.')
                .all(|s| s.as_bytes().first().is_some_and(u8::is_ascii_digit))
        })
}

/// Select this recipe's staged directories or already archived script outputs.
/// Only regular files ending in `.squashfs` can be exported by a script.
pub(crate) fn select_packages(
    pkg: &Package,
    entries: Vec<(String, Kind)>,
    kind: Kind,
    strict: bool,
) -> Result<Vec<String>, String> {
    let prefix = format!("{}.{}.", pkg.category(), pkg.name());
    let mut packages = Vec::new();
    for (name, actual) in entries {
        if kind == Kind::File && !name.ends_with(".squashfs") {
            continue;
        }
        if !name.starts_with(&prefix) || actual != kind {
            if strict {
                return Err(format!(
                    "{}: unexpected package output {name}",
                    pkg.full_name
                ));
            }
            continue;
        }
        packages.push(name);
    }
    if packages.is_empty() {
        return Err(format!(
            "{}: no matching packages were produced (expected {prefix}*)",
            pkg.full_name
        ));
    }
    Ok(packages)
}

/// The package file name of `$D/pkg/main/{sub}`: `sub`, with `.os.arch`
/// added when it doesn't end with an OS and arch already (as `squash`
/// does, for `….mod.1.0.perl5.40.0` directories).
fn package_name(sub: &str, os: &str, arch: &str) -> String {
    let mut parts = sub.rsplit('.');
    let (a, o) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if ["any", "linux"].contains(&o)
        && (a == "any" || a == arch || crate::vm::TARGETS.iter().any(|t| t.name == a))
    {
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
        && let Err(e) = publish_to(squash, &dir.join(name))
    {
        info!(
            "failed to copy {} to {}: {e}",
            squash.display(),
            dir.display()
        );
    }
}

/// A root build may be writing directly to the daemon's directory.
fn publish_to(src: &Path, dest: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut file = fs::File::open(src)?;
    let source = file.metadata()?;
    if fs::metadata(dest).is_ok_and(|m| (m.dev(), m.ino()) == (source.dev(), source.ino())) {
        return Ok(());
    }
    crate::image::copy_atomic(&mut file, dest)
}

/// Move everything in `src` into `dst` (image paths), merging directories
/// that exist in both.
fn move_contents(img: &Image, src: &str, dst: &str) -> Result<(), String> {
    for (name, kind) in img.read_dir(src).map_err(|e| format!("{src}: {e}"))? {
        let (from, to) = (format!("{src}/{name}"), format!("{dst}/{name}"));
        if kind == Kind::Dir && img.is_dir(&to) {
            move_contents(img, &from, &to)?;
            img.remove(&from).map_err(|err| err.to_string())?;
        } else {
            img.rename(&from, &to)
                .map_err(|err| format!("{from}: {err}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_interpreter_of_an_elf() {
        let of = |data: Vec<u8>| {
            elf_interpreter(&mut |off, buf| {
                let rest = data.get(off as usize..).unwrap_or(&[]);
                let n = rest.len().min(buf.len());
                buf[..n].copy_from_slice(&rest[..n]);
                Ok(n)
            })
            .unwrap()
        };
        // whatever runs this test is a dynamic executable
        let exe = std::env::current_exe().unwrap();
        let interp = of(fs::read(&exe).unwrap());
        assert!(interp.is_some_and(|i| i.contains("ld-")), "{exe:?}");
        let txt = b"#!/bin/sh\necho not an elf, but long enough to have a header....\n";
        assert_eq!(of(txt.to_vec()), None);
    }

    #[test]
    fn publishing_in_place_preserves_the_package() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("apkg-publish-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let src = dir.join("package.squashfs");
        let link = dir.join("other.squashfs");
        fs::write(&src, b"package").unwrap();
        fs::hard_link(&src, &link).unwrap();
        publish_to(&src, &src).unwrap();
        publish_to(&src, &link).unwrap();
        assert_eq!(fs::read(&src).unwrap(), b"package");
        assert_eq!(fs::metadata(&link).unwrap().nlink(), 2);
        let dest = dir.join("copy.squashfs");
        publish_to(&src, &dest).unwrap();
        assert_eq!(fs::read(dest).unwrap(), b"package");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_export_the_requested_package() {
        let pkg = Package {
            full_name: "cat/foo".into(),
            dir: "cat/foo".into(),
        };
        for (kind, suffix) in [(Kind::Dir, ""), (Kind::File, ".squashfs")] {
            let mine = format!("cat.foo.core.1.linux.amd64{suffix}");
            let other = format!("cat.foobar.core.1.linux.amd64{suffix}");
            let entries = vec![(mine.clone(), kind), (other.clone(), kind)];
            assert_eq!(
                select_packages(&pkg, entries.clone(), kind, false).unwrap(),
                std::slice::from_ref(&mine)
            );
            assert!(
                select_packages(&pkg, entries, kind, true)
                    .unwrap_err()
                    .contains(&other)
            );
            assert!(select_packages(&pkg, vec![(other, kind)], kind, false).is_err());
            assert!(select_packages(&pkg, vec![(mine, Kind::Symlink)], kind, false).is_err());
            assert!(select_packages(&pkg, vec![], kind, false).is_err());
        }
        assert!(
            select_packages(
                &pkg,
                vec![("cat.foo.log".into(), Kind::File)],
                Kind::File,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn declared_outputs_match_the_entire_emitted_set() {
        let pkg = Package {
            full_name: "cat/foo".into(),
            dir: "cat/foo".into(),
        };
        let select = |outputs: &[&str], staged: &[&str], strict| {
            let instructions = Instructions {
                outputs: outputs.iter().map(|s| s.to_string()).collect(),
                ..Instructions::default()
            };
            let entries = staged.iter().map(|s| (s.to_string(), Kind::Dir)).collect();
            select_staged_packages(
                &pkg,
                &instructions,
                entries,
                strict,
                "1.2",
                "linux",
                "amd64",
            )
        };
        let core = "cat.foo.core.1.2.linux.amd64";
        let doc = "cat.foo.doc.1.2";
        assert!(
            select(&[], &[core], true)
                .unwrap_err()
                .contains("requires declared outputs")
        );
        let unrelated = "cat.other.core.1.2";
        assert!(
            select(&[], &[core, unrelated], true)
                .unwrap_err()
                .contains("unexpected package output cat.other")
        );
        for strict in [true, false] {
            assert_eq!(
                select(&["doc", "core"], &[core, doc], strict).unwrap(),
                [core, doc]
            );
            assert!(
                select(&["core"], &[core, doc], strict)
                    .unwrap_err()
                    .contains("undeclared")
            );
            assert!(
                select(&["core", "doc"], &[core], strict)
                    .unwrap_err()
                    .contains("missing declared")
            );
        }
        for wrong in [
            "cat.foo.core.1.20.linux.amd64",
            "cat.foo.core.1.2.linux.arm",
            "cat.foo.core.1.2.freebsd.amd64",
            "cat.foo.core.1.2.py3.13",
        ] {
            assert!(
                select(&["core"], &[wrong], true)
                    .unwrap_err()
                    .contains(wrong)
            );
        }
        select(
            &["mod"],
            &[
                "cat.foo.mod.1.2.py3.13.linux.amd64",
                "cat.foo.mod.1.2.linux.amd64.py3.12",
                "cat.foo.mod.1.2.perl5.40.1",
            ],
            true,
        )
        .unwrap();
        for wrong in [
            "cat.foo.mod.1.20.py3.13",
            "cat.foo.mod.1.2.py3.13.linux.arm",
        ] {
            assert!(select(&["mod"], &[wrong], true).is_err());
        }
    }

    #[test]
    fn every_pinned_runtime_requires_its_own_module_and_perl_docs() {
        let pkg = Package {
            full_name: "cat/foo".into(),
            dir: Default::default(),
        };
        let i = Instructions {
            engine: "perl".into(),
            outputs: vec!["mod".into(), "doc".into()],
            runtimes: vec!["5.34.0".into(), "5.40.0".into()],
            ..Instructions::default()
        };
        let select = |outputs: &[&str]| {
            let entries = outputs
                .iter()
                .map(|s| (format!("cat.foo.{s}.linux.amd64"), Kind::Dir))
                .collect();
            select_staged_packages(&pkg, &i, entries, false, "1", "linux", "amd64")
        };
        let mut outputs = vec!["mod.1.perl5.34.0", "doc.1.perl5.34.0"];
        let missing = select(&outputs).unwrap_err();
        assert!(missing.contains("doc.perl5.40.0") && missing.contains("mod.perl5.40.0"));
        outputs.extend(["mod.1.perl5.40.0", "doc.1.perl5.40.0"]);
        assert_eq!(select(&outputs).unwrap().len(), 4);
        outputs.push("mod.1.py3.12.8");
        assert!(select(&outputs).unwrap_err().contains("unexpected runtime"));
    }

    #[test]
    fn every_bootstrap_abi_preserves_its_package_suffix_and_loader() {
        for target in crate::vm::TARGETS {
            let name = format!("cat.foo.core.1.{}", target.platform);
            assert_eq!(package_name(&name, "linux", target.name), name);
            let loader = format!("/lib{}/{}", target.libsuffix, target.loader);
            assert_eq!(
                fixed_interpreter(&loader, &crate::Port::builtin(target.name).unwrap()).unwrap(),
                format!("/pkg/main/sys-libs.glibc.libs.{}{loader}", target.platform)
            );
        }
    }

    #[test]
    fn new_port_keeps_its_own_loader_and_package_suffix() {
        let port = crate::Port::parse("name='armv7-local'\nabi='arm'").unwrap();
        let name = "cat.foo.core.1.linux.armv7-local";
        assert_eq!(package_name(name, "linux", &port.name), name);
        assert_eq!(
            fixed_interpreter("/lib/ld-linux-armhf.so.3", &port).as_deref(),
            Some("/pkg/main/sys-libs.glibc.libs.linux.armv7-local/lib/ld-linux-armhf.so.3")
        );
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
        assert!(
            fixed_interpreter(
                "/lib64/ld-linux-x86-64.so.2",
                &crate::Port::builtin("amd64").unwrap()
            )
            .is_some()
        );
        assert!(
            fixed_interpreter(
                "/pkg/main/sys-libs.glibc.libs.linux.amd64/lib64/ld-linux-x86-64.so.2",
                &crate::Port::builtin("amd64").unwrap()
            )
            .is_none()
        );
    }
}
