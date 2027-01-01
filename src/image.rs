//! [`Image`]: a build's disk, an ext4 filesystem in a sparse file.
//!
//! Everything a build writes goes there, never to a host directory: the
//! guest's root and `/pkg/main` changes, `/build` and the packages it makes.
//! The guest sees parts of the image as mounts ([`Image::mount`]); between
//! commands the host reads and changes the same image through fstool
//! ([`Image::read`], [`Image::rename`], …), with the image's own paths.
//!
//! Inside the image the build is root, as on a real disk: ownership and
//! permissions are stored as the guest sets them, and the host's user and
//! its permission checks don't come into it.

mod archive;

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use fstool::block::{BlockDevice, FileBackend};
use fstool::fs::{
    DeviceKind, EntryKind, FileAttrs, FileMeta, FileSource, Filesystem, OpenFlags, SetAttrs, ext,
};
use nixvm::fs::{Attrs, DirEntry, MountFs, NodeKind, SetTime, Time};

/// The image's size when none is given: the file is sparse, so this is a
/// ceiling, not what it takes on the host's disk.
pub const DEFAULT_SIZE: u64 = 128 << 30;

/// An ext4 image file, shared by the host and the guest's mounts.
#[derive(Clone)]
pub struct Image {
    inner: Arc<Mutex<Inner>>,
    path: PathBuf,
}

struct Inner {
    fs: ext::Ext,
    dev: FileBackend,
    read_only: bool,
}

impl fmt::Debug for Image {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Image({})", self.path.display())
    }
}

/// What [`Image::lstat`] tells of a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Meta {
    pub kind: Kind,
    /// Permission bits (`0o7777`).
    pub mode: u16,
    pub size: u64,
}

/// A node's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

impl Meta {
    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Dir
    }
    pub fn is_symlink(&self) -> bool {
        self.kind == Kind::Symlink
    }
}

impl Image {
    /// A new, empty image of `size` bytes at `path` (replacing a file there).
    ///
    /// # Errors
    /// The file can't be made, or the filesystem formatted.
    pub fn create(path: &Path, size: u64) -> io::Result<Self> {
        let size = size.max(64 << 20);
        let _ = std::fs::remove_file(path);
        let mut dev = FileBackend::create(path, size).map_err(to_io)?;
        let blocks = size / 4096;
        let mut opts = ext::FormatOpts::default();
        opts.kind = ext::FsKind::Ext4;
        opts.block_size = 4096;
        opts.blocks_count = u32::try_from(blocks)
            .map_err(|_| io::Error::other("image too large for 4 KiB blocks"))?;
        // one inode per 16 KiB, as mke2fs does by default
        opts.inodes_count = u32::try_from(size / 16384).unwrap_or(u32::MAX);
        let mut fs = ext::Ext::format_with(&mut dev, &opts).map_err(to_io)?;
        Filesystem::flush(&mut fs, &mut dev).map_err(to_io)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                fs,
                dev,
                read_only: false,
            })),
            path: path.to_path_buf(),
        })
    }

    /// The image at `path`, read-only: nothing is ever written to the file,
    /// so other processes can use it at the same time.
    ///
    /// # Errors
    /// The file can't be opened, or isn't an ext filesystem.
    pub fn open_read_only(path: &Path) -> io::Result<Self> {
        let mut dev = FileBackend::open_read_only(path).map_err(to_io)?;
        let fs = ext::Ext::open(&mut dev).map_err(to_io)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                fs,
                dev,
                read_only: true,
            })),
            path: path.to_path_buf(),
        })
    }

    /// Opened with [`Image::open_read_only`].
    pub fn read_only(&self) -> bool {
        self.lock().read_only
    }

    /// The image file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The image's directory `dir` (see [`Image::mkdir_all`]) as a guest
    /// mount.
    pub fn mount(&self, dir: &str) -> ImageMount {
        ImageMount {
            img: self.clone(),
            prefix: norm(dir),
        }
    }

    /// Regular files under `dir` (recursively, symlinks not followed) whose
    /// base name matches one of `patterns`, as sorted paths relative to it.
    pub fn find_files(&self, dir: &str, patterns: &[&str]) -> Vec<String> {
        let mut res = Vec::new();
        self.walk(dir, &mut |p, kind| {
            let base = p.rsplit('/').next().unwrap_or(p);
            if kind == Kind::File
                && patterns
                    .iter()
                    .any(|pat| crate::util::glob_match(pat, base))
            {
                res.push(p.to_string());
            }
        });
        res.sort();
        res
    }

    /// Write what's pending to the file.
    ///
    /// # Errors
    /// An I/O error.
    pub fn flush(&self) -> io::Result<()> {
        let mut g = self.lock();
        if g.read_only {
            return Ok(());
        }
        let Inner { fs, dev, .. } = &mut *g;
        Filesystem::flush(fs, dev).map_err(to_io)?;
        dev.sync().map_err(to_io)
    }

    // ---- host side: paths are the image's, absolute ---------------------

    /// `p`'s metadata, symlinks not followed.
    pub fn lstat(&self, p: &str) -> Option<Meta> {
        self.lock().attrs(&norm(p)).map(|a| Meta {
            kind: match a.kind {
                EntryKind::Regular => Kind::File,
                EntryKind::Dir => Kind::Dir,
                EntryKind::Symlink => Kind::Symlink,
                _ => Kind::Other,
            },
            mode: a.mode & 0o7777,
            size: a.size,
        })
    }

    /// Something (even a dangling symlink) is at `p`.
    pub fn exists(&self, p: &str) -> bool {
        self.lstat(p).is_some()
    }

    /// `p` is a directory, not a symlink to one.
    pub fn is_dir(&self, p: &str) -> bool {
        self.lstat(p).is_some_and(|m| m.is_dir())
    }

    /// The names in directory `p`, sorted, with their kinds.
    ///
    /// # Errors
    /// `p` isn't a directory.
    pub fn read_dir(&self, p: &str) -> io::Result<Vec<(String, Kind)>> {
        let mut v: Vec<(String, Kind)> = self
            .lock()
            .readdir(&norm(p))?
            .into_iter()
            .map(|e| {
                let k = match e.kind {
                    NodeKind::File => Kind::File,
                    NodeKind::Dir => Kind::Dir,
                    NodeKind::Symlink => Kind::Symlink,
                    _ => Kind::Other,
                };
                (e.name, k)
            })
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(v)
    }

    /// Every node under `dir` (not `dir` itself), depth first, as paths
    /// relative to `dir`; symlinks not followed.
    pub fn walk(&self, dir: &str, f: &mut dyn FnMut(&str, Kind)) {
        fn go(img: &Image, base: &str, rel: &str, f: &mut dyn FnMut(&str, Kind)) {
            let here = if rel.is_empty() {
                base.to_string()
            } else {
                format!("{base}/{rel}")
            };
            let Ok(list) = img.read_dir(&here) else {
                return;
            };
            for (name, kind) in list {
                let r = if rel.is_empty() {
                    name
                } else {
                    format!("{rel}/{name}")
                };
                f(&r, kind);
                if kind == Kind::Dir {
                    go(img, base, &r, f);
                }
            }
        }
        go(self, &norm(dir), "", f);
    }

    /// The contents of file `p`.
    ///
    /// # Errors
    /// `p` isn't a readable file.
    pub fn read(&self, p: &str) -> io::Result<Vec<u8>> {
        let mut g = self.lock();
        let Inner { fs, dev, .. } = &mut *g;
        let mut r = fs.read_file(dev, Path::new(&norm(p))).map_err(to_io)?;
        let mut v = Vec::new();
        r.read_to_end(&mut v)?;
        Ok(v)
    }

    /// Up to `buf.len()` bytes of file `p` from `off`.
    ///
    /// # Errors
    /// `p` isn't a readable file.
    pub fn read_at(&self, p: &str, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.lock().read_at(&norm(p), off, buf)
    }

    /// Make file `p` (replacing one there) holding `data`, mode `mode`.
    ///
    /// # Errors
    /// The parent is missing, or the image is full.
    pub fn write(&self, p: &str, data: &[u8], mode: u32) -> io::Result<()> {
        let p = norm(p);
        let mut g = self.lock();
        if g.attrs(&p).is_some() {
            g.unlink(&p)?;
        }
        g.create_from(
            &p,
            FileSource::Reader {
                reader: Box::new(io::Cursor::new(data.to_vec())),
                len: data.len() as u64,
            },
            mode,
        )
    }

    /// Copy host file `host` to `p` (replacing one there), keeping its mode.
    ///
    /// # Errors
    /// `host` can't be read, or `p` written.
    pub fn copy_in(&self, host: &Path, p: &str) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(host)?.permissions().mode() & 0o7777;
        let p = norm(p);
        let mut g = self.lock();
        if g.attrs(&p).is_some() {
            g.unlink(&p)?;
        }
        g.create_from(&p, FileSource::HostPath(host.to_path_buf()), mode)
    }

    /// Copy file `p` out to host file `host` (replacing it).
    ///
    /// # Errors
    /// `p` can't be read, or `host` written.
    pub fn copy_out(&self, p: &str, host: &Path) -> io::Result<()> {
        let mut g = self.lock();
        let Inner { fs, dev, .. } = &mut *g;
        let mut r = fs.read_file(dev, Path::new(&norm(p))).map_err(to_io)?;
        copy_atomic(&mut r, host)
    }

    /// Make directory `p` and its missing parents.
    ///
    /// # Errors
    /// Something other than a directory is in the way.
    pub fn mkdir_all(&self, p: &str, mode: u32) -> io::Result<()> {
        let p = norm(p);
        let mut g = self.lock();
        let mut cur = String::new();
        for c in p.split('/').filter(|c| !c.is_empty()) {
            cur.push('/');
            cur.push_str(c);
            match g.attrs(&cur) {
                Some(a) if a.kind == EntryKind::Dir => {}
                Some(_) => return Err(errno(ENOTDIR)),
                None => g.mkdir(&cur, mode)?,
            }
        }
        Ok(())
    }

    /// Remove file, symlink or empty directory `p`.
    ///
    /// # Errors
    /// Nothing there, or a directory that isn't empty.
    pub fn remove(&self, p: &str) -> io::Result<()> {
        let p = norm(p);
        let mut g = self.lock();
        match g.attrs(&p) {
            Some(a) if a.kind == EntryKind::Dir => g.rmdir(&p),
            Some(_) => g.unlink(&p),
            None => Err(errno(ENOENT)),
        }
    }

    /// Remove `p` and everything under it; nothing there is fine.
    ///
    /// # Errors
    /// An I/O error.
    pub fn remove_all(&self, p: &str) -> io::Result<()> {
        let p = norm(p);
        let Some(m) = self.lstat(&p) else {
            return Ok(());
        };
        if m.is_dir() {
            for (name, _) in self.read_dir(&p)? {
                self.remove_all(&format!("{p}/{name}"))?;
            }
        }
        self.remove(&p)
    }

    /// Rename `from` to `to`, replacing what's there as `rename(2)` does.
    ///
    /// # Errors
    /// As `rename(2)`.
    pub fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.lock().rename(&norm(from), &norm(to))
    }

    /// Make symlink `p` to `target`.
    ///
    /// # Errors
    /// Something is at `p` already.
    pub fn symlink(&self, target: &str, p: &str) -> io::Result<()> {
        self.lock().symlink(target, &norm(p))
    }

    /// Symlink `p`'s target.
    ///
    /// # Errors
    /// `p` isn't a symlink.
    pub fn readlink(&self, p: &str) -> io::Result<String> {
        self.lock().readlink(&norm(p))
    }
}

/// Copy into a private file beside the destination so concurrent exports
/// only replace one another once all the data has been written.
pub(crate) fn copy_atomic(src: &mut impl Read, dest: &Path) -> io::Result<()> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let (tmp, mut file) = loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmp = dest.with_file_name(format!(".apkg-{}-{n}.part", std::process::id()));
        match std::fs::File::create_new(&tmp) {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let result = (|| {
        io::copy(src, &mut file)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, dest)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

impl Drop for Inner {
    fn drop(&mut self) {
        if !self.read_only {
            let _ = Filesystem::flush(&mut self.fs, &mut self.dev);
        }
    }
}

// ---- the operations, on normalized absolute paths --------------------------

const ENOENT: i32 = 2;
const EEXIST: i32 = 17;
const ENOTDIR: i32 = 20;
const EISDIR: i32 = 21;
const EINVAL: i32 = 22;
const ENODATA: i32 = 61;
const ENOTEMPTY: i32 = 39;

fn errno(e: i32) -> io::Error {
    io::Error::from_raw_os_error(e)
}

/// fstool errors as errnos; what a path lookup failed with is checked
/// beforehand, where it matters.
fn to_io(e: fstool::Error) -> io::Error {
    match e {
        fstool::Error::Io(e) => e,
        fstool::Error::InvalidArgument(m) if m.contains("no space") || m.contains("full") => {
            errno(28) // ENOSPC
        }
        fstool::Error::InvalidArgument(_) => errno(ENOENT),
        fstool::Error::Unsupported(_) => errno(95), // EOPNOTSUPP
        _ => errno(5),                              // EIO
    }
}

/// `p` as an absolute path without `.`, empty components or a trailing `/`.
fn norm(p: &str) -> String {
    let mut s = String::new();
    for c in p.split('/').filter(|c| !c.is_empty() && *c != ".") {
        s.push('/');
        s.push_str(c);
    }
    if s.is_empty() { "/".into() } else { s }
}

fn parent(p: &str) -> &str {
    match p.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &p[..i],
    }
}

fn now() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u32::try_from(d.as_secs()).unwrap_or(u32::MAX))
}

fn meta(mode: u32) -> FileMeta {
    let t = now();
    FileMeta {
        mode: (mode & 0o7777) as u16,
        uid: 0,
        gid: 0,
        mtime: t,
        atime: t,
        ctime: t,
    }
}

fn node_kind(k: EntryKind) -> NodeKind {
    match k {
        EntryKind::Dir => NodeKind::Dir,
        EntryKind::Symlink => NodeKind::Symlink,
        EntryKind::Char => NodeKind::CharDevice,
        EntryKind::Block => NodeKind::BlockDevice,
        EntryKind::Fifo => NodeKind::Fifo,
        EntryKind::Socket => NodeKind::Socket,
        _ => NodeKind::File,
    }
}

impl Inner {
    fn attrs(&mut self, p: &str) -> Option<FileAttrs> {
        self.fs.getattr(&mut self.dev, Path::new(p)).ok()
    }

    /// `p` can be made: nothing is there, and its parent is a directory.
    fn check_new(&mut self, p: &str) -> io::Result<()> {
        if p == "/" || self.attrs(p).is_some() {
            return Err(errno(EEXIST));
        }
        match self.attrs(parent(p)) {
            Some(a) if a.kind == EntryKind::Dir => Ok(()),
            Some(_) => Err(errno(ENOTDIR)),
            None => Err(errno(ENOENT)),
        }
    }

    fn create_from(&mut self, p: &str, src: FileSource, mode: u32) -> io::Result<()> {
        self.check_new(p)?;
        self.fs
            .create_file(&mut self.dev, Path::new(p), src, meta(mode))
            .map_err(to_io)
    }

    fn mkdir(&mut self, p: &str, mode: u32) -> io::Result<()> {
        self.check_new(p)?;
        self.fs
            .create_dir(&mut self.dev, Path::new(p), meta(mode))
            .map_err(to_io)
    }

    fn unlink(&mut self, p: &str) -> io::Result<()> {
        match self.attrs(p) {
            None => Err(errno(ENOENT)),
            Some(a) if a.kind == EntryKind::Dir => Err(errno(EISDIR)),
            Some(_) => self.fs.remove(&mut self.dev, Path::new(p)).map_err(to_io),
        }
    }

    fn rmdir(&mut self, p: &str) -> io::Result<()> {
        match self.attrs(p) {
            None => Err(errno(ENOENT)),
            Some(a) if a.kind != EntryKind::Dir => Err(errno(ENOTDIR)),
            Some(_) if p == "/" => Err(errno(16)), // EBUSY
            Some(_) => {
                if !self.readdir(p)?.is_empty() {
                    return Err(errno(ENOTEMPTY));
                }
                self.fs.remove(&mut self.dev, Path::new(p)).map_err(to_io)
            }
        }
    }

    fn readdir(&mut self, p: &str) -> io::Result<Vec<DirEntry>> {
        match self.attrs(p) {
            None => return Err(errno(ENOENT)),
            Some(a) if a.kind != EntryKind::Dir => return Err(errno(ENOTDIR)),
            Some(_) => {}
        }
        Ok(self
            .fs
            .list(&mut self.dev, Path::new(p))
            .map_err(to_io)?
            .into_iter()
            .filter(|e| e.name != "." && e.name != "..")
            .map(|e| DirEntry {
                name: e.name,
                kind: node_kind(e.kind),
                inode: u64::from(e.inode),
            })
            .collect())
    }

    fn read_at(&mut self, p: &str, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        match self.attrs(p) {
            None => return Err(errno(ENOENT)),
            Some(a) if a.kind == EntryKind::Dir => return Err(errno(EISDIR)),
            Some(a) if off >= a.size => return Ok(0),
            Some(_) => {}
        }
        let mut h = self
            .fs
            .open_file_ro(&mut self.dev, Path::new(p))
            .map_err(to_io)?;
        h.seek(SeekFrom::Start(off))?;
        let mut n = 0;
        while n < buf.len() {
            match h.read(&mut buf[n..])? {
                0 => break,
                k => n += k,
            }
        }
        Ok(n)
    }

    fn write_at(&mut self, p: &str, off: u64, buf: &[u8]) -> io::Result<usize> {
        match self.attrs(p) {
            None => return Err(errno(ENOENT)),
            Some(a) if a.kind == EntryKind::Dir => return Err(errno(EISDIR)),
            Some(_) => {}
        }
        let flags = OpenFlags {
            create: false,
            truncate: false,
            append: false,
        };
        let mut h = self
            .fs
            .open_file_rw(&mut self.dev, Path::new(p), flags, None)
            .map_err(to_io)?;
        h.seek(SeekFrom::Start(off))?;
        h.write_all(buf)?;
        h.flush()?;
        drop(h);
        let t = now();
        let _ = self.fs.set_attrs(
            &mut self.dev,
            Path::new(p),
            SetAttrs {
                mtime: Some(t),
                ctime: Some(t),
                ..SetAttrs::default()
            },
        );
        Ok(buf.len())
    }

    fn truncate(&mut self, p: &str, len: u64) -> io::Result<()> {
        match self.attrs(p) {
            None => return Err(errno(ENOENT)),
            Some(a) if a.kind == EntryKind::Dir => return Err(errno(EISDIR)),
            Some(_) => {}
        }
        Filesystem::truncate(&mut self.fs, &mut self.dev, Path::new(p), len).map_err(to_io)?;
        let t = now();
        let _ = self.fs.set_attrs(
            &mut self.dev,
            Path::new(p),
            SetAttrs {
                mtime: Some(t),
                ctime: Some(t),
                ..SetAttrs::default()
            },
        );
        Ok(())
    }

    fn set(&mut self, p: &str, attrs: SetAttrs) -> io::Result<()> {
        if self.attrs(p).is_none() {
            return Err(errno(ENOENT));
        }
        self.fs
            .set_attrs(&mut self.dev, Path::new(p), attrs)
            .map_err(to_io)
    }

    fn set_mode(&mut self, p: &str, mode: u32) -> io::Result<()> {
        self.set(
            p,
            SetAttrs {
                mode: Some((mode & 0o7777) as u16),
                ctime: Some(now()),
                ..SetAttrs::default()
            },
        )
    }

    fn symlink(&mut self, target: &str, p: &str) -> io::Result<()> {
        self.check_new(p)?;
        self.fs
            .create_symlink(&mut self.dev, Path::new(p), Path::new(target), meta(0o777))
            .map_err(to_io)
    }

    fn readlink(&mut self, p: &str) -> io::Result<String> {
        match self.attrs(p) {
            None => Err(errno(ENOENT)),
            Some(a) if a.kind != EntryKind::Symlink => Err(errno(EINVAL)),
            Some(_) => self
                .fs
                .read_symlink(&mut self.dev, Path::new(p))
                .map(|t| t.to_string_lossy().into_owned())
                .map_err(to_io),
        }
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        let src = self.attrs(from).ok_or_else(|| errno(ENOENT))?;
        if from == to {
            return Ok(());
        }
        if to.starts_with(&format!("{from}/")) {
            return Err(errno(EINVAL));
        }
        match self.attrs(to) {
            Some(dst) if dst.inode == src.inode => return Ok(()),
            Some(dst) => match (src.kind == EntryKind::Dir, dst.kind == EntryKind::Dir) {
                (true, true) => self.rmdir(to)?,
                (true, false) => return Err(errno(ENOTDIR)),
                (false, true) => return Err(errno(EISDIR)),
                (false, false) => self.unlink(to)?,
            },
            None => match self.attrs(parent(to)) {
                Some(a) if a.kind == EntryKind::Dir => {}
                Some(_) => return Err(errno(ENOTDIR)),
                None => return Err(errno(ENOENT)),
            },
        }
        Filesystem::rename(&mut self.fs, &mut self.dev, Path::new(from), Path::new(to))
            .map_err(to_io)
    }
}

// ---- the guest's view -------------------------------------------------------

/// A directory of an [`Image`], mounted in the guest.
#[derive(Clone)]
pub struct ImageMount {
    img: Image,
    /// The directory, normalized (`/` for the whole image).
    prefix: String,
}

impl fmt::Debug for ImageMount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ImageMount({:?} of {:?})", self.prefix, self.img)
    }
}

impl ImageMount {
    fn p(&self, rel: &str) -> String {
        let rel = norm(rel);
        if self.prefix == "/" {
            rel
        } else if rel == "/" {
            self.prefix.clone()
        } else {
            format!("{}{rel}", self.prefix)
        }
    }

    fn with<T>(&self, f: impl FnOnce(&mut Inner) -> T) -> T {
        f(&mut self.img.lock())
    }
}

impl MountFs for ImageMount {
    fn stat(&mut self, rel: &str) -> Option<Attrs> {
        let p = self.p(rel);
        let a = self.with(|g| g.attrs(&p))?;
        let kind = node_kind(a.kind);
        let type_bits = match kind {
            NodeKind::File => 0o100_000,
            NodeKind::Dir => 0o040_000,
            NodeKind::Symlink => 0o120_000,
            NodeKind::CharDevice => 0o020_000,
            NodeKind::BlockDevice => 0o060_000,
            NodeKind::Fifo => 0o010_000,
            NodeKind::Socket => 0o140_000,
        };
        let mut attrs = Attrs::new(kind, type_bits | u32::from(a.mode & 0o7777));
        attrs.size = a.size;
        attrs.uid = a.uid;
        attrs.gid = a.gid;
        attrs.atime = Time::secs(i64::from(a.atime));
        attrs.mtime = Time::secs(i64::from(a.mtime));
        attrs.ctime = Time::secs(i64::from(a.ctime));
        attrs.inode = u64::from(a.inode);
        attrs.nlink = a.nlink;
        attrs.rdev = u64::from(a.rdev);
        attrs.blocks = Some(a.blocks);
        Some(attrs)
    }

    fn read_at(&mut self, rel: &str, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let p = self.p(rel);
        self.with(|g| g.read_at(&p, off, buf))
    }

    fn readdir(&mut self, rel: &str) -> io::Result<Vec<DirEntry>> {
        let p = self.p(rel);
        self.with(|g| g.readdir(&p))
    }

    fn fs_type(&self) -> &'static str {
        "ext4"
    }

    fn read_only(&self) -> bool {
        self.img.read_only()
    }

    fn write_at(&mut self, rel: &str, off: u64, buf: &[u8]) -> io::Result<usize> {
        let p = self.p(rel);
        self.with(|g| g.write_at(&p, off, buf))
    }

    fn create(&mut self, rel: &str, mode: u32) -> io::Result<()> {
        let p = self.p(rel);
        self.with(|g| g.create_from(&p, FileSource::Zero(0), mode))
    }

    fn mkdir(&mut self, rel: &str, mode: u32) -> io::Result<()> {
        let p = self.p(rel);
        self.with(|g| g.mkdir(&p, mode))
    }

    fn mknod(&mut self, rel: &str, mode: u32) -> io::Result<()> {
        let p = self.p(rel);
        let kind = match mode & 0o170_000 {
            0o020_000 => DeviceKind::Char,
            0o060_000 => DeviceKind::Block,
            0o010_000 => DeviceKind::Fifo,
            0o140_000 => DeviceKind::Socket,
            0 | 0o100_000 => return self.create(rel, mode),
            _ => return Err(errno(EINVAL)),
        };
        self.with(|g| {
            g.check_new(&p)?;
            g.fs.create_device(&mut g.dev, Path::new(&p), kind, 0, 0, meta(mode))
                .map_err(to_io)
        })
    }

    fn unlink(&mut self, rel: &str) -> io::Result<()> {
        let p = self.p(rel);
        self.with(|g| g.unlink(&p))
    }

    fn rmdir(&mut self, rel: &str) -> io::Result<()> {
        let p = self.p(rel);
        self.with(|g| g.rmdir(&p))
    }

    fn truncate(&mut self, rel: &str, len: u64) -> io::Result<()> {
        let p = self.p(rel);
        self.with(|g| g.truncate(&p, len))
    }

    fn set_times(&mut self, rel: &str, atime: SetTime, mtime: SetTime) -> io::Result<()> {
        let p = self.p(rel);
        let t = |s: SetTime| match s {
            SetTime::Omit => None,
            SetTime::Now => Some(now()),
            SetTime::Set { sec, .. } => Some(u32::try_from(sec.max(0)).unwrap_or(u32::MAX)),
        };
        let attrs = SetAttrs {
            atime: t(atime),
            mtime: t(mtime),
            ctime: Some(now()),
            ..SetAttrs::default()
        };
        self.with(|g| g.set(&p, attrs))
    }

    fn set_owner(&mut self, rel: &str, uid: Option<u32>, gid: Option<u32>) -> io::Result<()> {
        let p = self.p(rel);
        let attrs = SetAttrs {
            uid,
            gid,
            ctime: Some(now()),
            ..SetAttrs::default()
        };
        self.with(|g| g.set(&p, attrs))
    }

    fn set_mode(&mut self, rel: &str, mode: u32) -> io::Result<()> {
        let p = self.p(rel);
        self.with(|g| g.set_mode(&p, mode))
    }

    fn symlink(&mut self, target: &str, linkpath: &str) -> io::Result<()> {
        let p = self.p(linkpath);
        self.with(|g| g.symlink(target, &p))
    }

    fn readlink(&mut self, rel: &str) -> io::Result<String> {
        let p = self.p(rel);
        self.with(|g| g.readlink(&p))
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        let (from, to) = (self.p(from), self.p(to));
        self.with(|g| g.rename(&from, &to))
    }

    fn link(&mut self, old_rel: &str, new_rel: &str) -> io::Result<()> {
        let (old, new) = (self.p(old_rel), self.p(new_rel));
        self.with(|g| {
            match g.attrs(&old) {
                None => return Err(errno(ENOENT)),
                Some(a) if a.kind == EntryKind::Dir => return Err(errno(1)), // EPERM
                Some(_) => {}
            }
            g.check_new(&new)?;
            g.fs.hardlink(&mut g.dev, Path::new(&old), Path::new(&new))
                .map_err(to_io)
        })
    }

    fn check_write(&mut self, _rel: &str) -> io::Result<()> {
        Ok(())
    }

    fn getxattr(&mut self, rel: &str, name: &str) -> io::Result<Vec<u8>> {
        let p = self.p(rel);
        self.with(|g| {
            if g.attrs(&p).is_none() {
                return Err(errno(ENOENT));
            }
            g.fs.list_xattrs(&mut g.dev, Path::new(&p))
                .map_err(to_io)?
                .into_iter()
                .find(|x| x.name == name)
                .map(|x| x.value)
                .ok_or_else(|| errno(ENODATA))
        })
    }

    fn setxattr(&mut self, rel: &str, name: &str, value: &[u8]) -> io::Result<()> {
        let p = self.p(rel);
        self.with(|g| {
            if g.attrs(&p).is_none() {
                return Err(errno(ENOENT));
            }
            g.fs.set_xattr(&mut g.dev, Path::new(&p), name, value)
                .map_err(to_io)
        })
    }

    fn listxattr(&mut self, rel: &str) -> io::Result<Vec<String>> {
        let p = self.p(rel);
        self.with(|g| {
            if g.attrs(&p).is_none() {
                return Err(errno(ENOENT));
            }
            Ok(g.fs
                .list_xattrs(&mut g.dev, Path::new(&p))
                .map_err(to_io)?
                .into_iter()
                .map(|x| x.name)
                .collect())
        })
    }

    fn removexattr(&mut self, rel: &str, name: &str) -> io::Result<()> {
        let p = self.p(rel);
        self.with(|g| {
            if g.attrs(&p).is_none() {
                return Err(errno(ENOENT));
            }
            g.fs.remove_xattr(&mut g.dev, Path::new(&p), name)
                .map_err(|e| match to_io(e) {
                    e if e.raw_os_error() == Some(ENOENT) => errno(ENODATA),
                    e => e,
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(name: &str) -> (Image, PathBuf) {
        let path =
            std::env::temp_dir().join(format!("apkg-image-{name}-{}.ext4", std::process::id()));
        (Image::create(&path, 256 << 20).unwrap(), path)
    }

    #[test]
    fn concurrent_exports_only_publish_complete_files() {
        use std::fs;
        let dir = std::env::temp_dir().join(format!("apkg-export-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let dest = dir.join("package.squashfs");
        std::thread::scope(|scope| {
            for n in 0..4 {
                let path = &dest;
                scope.spawn(move || copy_atomic(&mut vec![n; 65536].as_slice(), path).unwrap());
            }
        });
        let data = fs::read(&dest).unwrap();
        assert_eq!(data.len(), 65536);
        assert!(data.iter().all(|&n| n == data[0]));

        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn posix_semantics_through_a_mount() {
        let (img, path) = img("posix");
        img.mkdir_all("/build", 0o755).unwrap();
        let mut m = img.mount("/build");
        m.mkdir("d", 0o555).unwrap();
        // root writes in a read-only directory, to a file made read-only
        m.create("d/f", 0).unwrap();
        assert_eq!(m.write_at("d/f", 0, b"hello").unwrap(), 5);
        assert_eq!(m.write_at("d/f", 8000, b"!").unwrap(), 1);
        let mut buf = [0u8; 5];
        assert_eq!(m.read_at("d/f", 0, &mut buf).unwrap(), 5);
        assert_eq!(&buf, b"hello");
        assert_eq!(m.stat("d/f").unwrap().size, 8001);
        assert_eq!(m.stat("d").unwrap().mode & 0o7777, 0o555);
        assert_eq!(
            m.create("d/f", 0o644).unwrap_err().raw_os_error(),
            Some(EEXIST)
        );
        // rename replaces
        m.create("d/g", 0o644).unwrap();
        m.rename("d/g", "d/f").unwrap();
        assert_eq!(m.stat("d/f").unwrap().size, 0);
        assert!(m.stat("d/g").is_none());
        assert_eq!(m.rmdir("d").unwrap_err().raw_os_error(), Some(ENOTEMPTY));
        m.link("d/f", "d/h").unwrap();
        assert_eq!(m.stat("d/h").unwrap().nlink, 2);
        m.symlink("f", "d/l").unwrap();
        assert_eq!(m.readlink("d/l").unwrap(), "f");
        assert_eq!(m.readlink("d/f").unwrap_err().raw_os_error(), Some(EINVAL));
        m.set_owner("d/f", Some(33), Some(44)).unwrap();
        let a = m.stat("d/f").unwrap();
        assert_eq!((a.uid, a.gid), (33, 44));
        m.set_mode("d/f", 0o4755).unwrap();
        assert_eq!(m.stat("d/f").unwrap().mode, 0o104_755);
        let names: Vec<_> = m
            .readdir("d")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names.len(), 3, "{names:?}");
        // the host sees the same tree
        assert!(img.is_dir("/build/d"));
        assert_eq!(img.readlink("/build/d/l").unwrap(), "f");
        drop(m);
        img.remove_all("/build/d").unwrap();
        assert!(!img.exists("/build/d"));
        drop(img);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn failed_export_preserves_old_file() {
        let dir = std::env::temp_dir().join(format!("apkg-atomic-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let dest = dir.join("pkg.squashfs");
        std::fs::write(&dest, "old").unwrap();
        let unreadable = std::fs::File::open(&dir).unwrap();
        let mut interrupted = b"partial".as_slice().chain(unreadable);
        assert!(copy_atomic(&mut interrupted, &dest).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn exported_bootstrap_root_can_be_mounted_by_nixvm() {
        use nixvm::fs::FsToolMount;
        let (img, path) = img("squash");
        let out = path.with_extension("squashfs");
        img.mkdir_all("/tree/bin", 0o755).unwrap();
        let data = vec![0xab; 300_000];
        img.write("/tree/bin/tool", &data, 0o755).unwrap();
        img.write("/tree/empty", b"", 0o644).unwrap();
        img.symlink("tool", "/tree/bin/link").unwrap();
        img.mount("/tree").link("bin/tool", "other").unwrap();
        img.squash("/tree", "/out.sqfs", 1710000000).unwrap();
        img.copy_out("/out.sqfs", &out).unwrap();
        {
            use sha2::{Digest, Sha256};
            let summary = crate::archive::inspect(&out, false, false).unwrap();
            assert!(summary.entries.is_none() && !summary.verified);
            let report = crate::archive::inspect(&out, true, true).unwrap();
            assert_eq!(
                report.sha256,
                hex::encode(Sha256::digest(std::fs::read(&out).unwrap()))
            );
            assert_eq!(summary.sha256, report.sha256);
            let batch = crate::archive::inspect_many(
                &[out.clone(), out.with_extension("missing"), out.clone()],
                false,
                true,
                3,
            );
            assert!(batch[1].as_ref().unwrap_err().contains("missing"));
            for index in [0, 2] {
                let verified = batch[index].as_ref().unwrap();
                assert!(verified.verified && verified.entries.is_none());
                assert_eq!(verified.sha256, summary.sha256);
            }
            let entries = report.entries.unwrap();
            assert_eq!(
                entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
                ["/", "/bin", "/bin/link", "/bin/tool", "/empty", "/other"]
            );
            assert_eq!(entries[2].target.as_deref(), Some("tool"));
            assert_eq!(entries[3].mode, 0o755);
            assert_eq!(entries[3].sha256, Some(hex::encode(Sha256::digest(&data))));
            assert_eq!(entries[3].inode, entries[5].inode);
            assert_eq!(entries[3].sha256, entries[5].sha256);
            assert_eq!(entries[4].size, 0);
        }
        let mut mount = FsToolMount::open_squashfs(&out).unwrap();
        let mut bytes = vec![0; data.len()];
        for file in ["bin/tool", "other"] {
            let attr = mount.stat(file).unwrap();
            assert_eq!(attr.mode & 0o777, 0o755);
            assert_eq!(attr.uid, 0);
            let mut offset = 0;
            while offset < data.len() {
                let n = mount
                    .read_at(file, offset as u64, &mut bytes[offset..])
                    .unwrap();
                assert_ne!(n, 0);
                offset += n;
            }
            assert_eq!(bytes, data);
        }
        assert_eq!(mount.readlink("bin/link").unwrap(), "tool");
        assert_eq!(mount.stat("empty").unwrap().size, 0);
        drop(mount);
        // The first compressed data block follows the 96-byte superblock.
        // A readable directory tree alone does not establish that files open.
        let mut bytes = std::fs::read(&out).unwrap();
        bytes[96..100].fill(0);
        std::fs::write(&out, bytes).unwrap();
        crate::archive::inspect(&out, true, false).unwrap();
        let error = crate::archive::inspect(&out, false, true).unwrap_err();
        assert!(
            error.contains("/bin/tool:") || error.contains("/other:"),
            "{error}"
        );
        drop(img);
        std::fs::remove_file(out).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn host_side_files() {
        let (img, path) = img("host");
        img.mkdir_all("/a/b", 0o755).unwrap();
        img.write("/a/b/x", b"data", 0o600).unwrap();
        img.write("/a/b/x", b"more data", 0o600).unwrap();
        assert_eq!(img.read("/a/b/x").unwrap(), b"more data");
        img.rename("/a", "/c").unwrap();
        assert_eq!(img.read("/c/b/x").unwrap(), b"more data");
        assert_eq!(img.lstat("/c/b/x").unwrap().mode, 0o600);
        let out = path.with_extension("out");
        img.copy_out("/c/b/x", &out).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"more data");
        img.copy_in(&out, "/in").unwrap();
        assert_eq!(img.read("/in").unwrap(), b"more data");
        std::fs::remove_file(out).unwrap();
        let mut seen = Vec::new();
        img.walk("/c", &mut |p, _| seen.push(p.to_string()));
        assert_eq!(seen, ["b", "b/x"]);
        drop(img);
        std::fs::remove_file(path).unwrap();
    }
}
