//! [`OwnerMap`]: host directories as the guest's root user sees them.
//!
//! The build runs as root in the guest, but what it writes to a host
//! directory (nixvm's [`Passthrough`](nixvm::fs::Passthrough)) is owned by
//! the invoking host user, and the guest would see that uid. Tools that
//! record ownership (`mksquashfs`, `tar`, `cp -a`) would then bake the host
//! uid into packages. This wrapper shows the host user's files as owned by
//! root (as a user namespace mapping the user to root would), and takes
//! `chown` as done: the host user can't give files away anyway.
//!
//! Root also ignores directory permissions: a build extracting a tarball
//! with a `0555` directory, or running `sed -i` in one, expects to create
//! and remove entries there. The host user can't, so an entry operation
//! refused with `EACCES` is retried with the host user's own parent
//! directories made writable for the moment, their mode restored after.

use std::io;
use std::sync::Arc;

use nixvm::fs::blockdev::SharedDisks;
use nixvm::fs::{Attrs, DirEntry, MountFs, PageSource, PageStore, SetTime};

/// `F` with the host user's uid/gid shown as 0, and ownership changes
/// accepted without effect.
#[derive(Debug)]
pub struct OwnerMap<F> {
    inner: F,
    /// The host uid and gid shown as root's.
    uid: u32,
    gid: u32,
}

impl<F: MountFs> OwnerMap<F> {
    /// `inner`, with files of host `uid`/`gid` shown as root's.
    pub fn new(inner: F, uid: u32, gid: u32) -> Self {
        Self { inner, uid, gid }
    }

    /// `op`, as root would see it: refused with `EACCES`, it runs again
    /// with the parent directories of `rels` that the host user owns but
    /// can't write made writable, then their modes are put back.
    fn as_root<T>(
        &mut self,
        rels: &[&str],
        mut op: impl FnMut(&mut F) -> io::Result<T>,
    ) -> io::Result<T> {
        let res = op(&mut self.inner);
        if !matches!(&res, Err(e) if e.raw_os_error() == Some(EACCES)) {
            return res;
        }
        let mut opened: Vec<(&str, u32)> = Vec::new();
        for rel in rels {
            let dir = parent(rel);
            if opened.iter().any(|(d, _)| *d == dir) {
                continue;
            }
            let Some(a) = self.inner.stat(dir) else {
                continue;
            };
            let perm = a.mode & 0o7777;
            if a.uid == self.uid
                && perm & 0o300 != 0o300
                && self.inner.set_mode(dir, perm | 0o700).is_ok()
            {
                opened.push((dir, perm));
            }
        }
        if opened.is_empty() {
            return res;
        }
        let res = op(&mut self.inner);
        for (dir, perm) in opened {
            let _ = self.inner.set_mode(dir, perm);
        }
        res
    }
}

const EACCES: i32 = 13;

/// The directory `rel` is in (`""` for the mount's root).
fn parent(rel: &str) -> &str {
    let rel = rel.trim_end_matches('/');
    rel.rsplit_once('/').map_or("", |(d, _)| d)
}

impl<F: MountFs> MountFs for OwnerMap<F> {
    fn stat(&mut self, rel: &str) -> Option<Attrs> {
        let (uid, gid) = (self.uid, self.gid);
        self.inner.stat(rel).map(|mut a| {
            if a.uid == uid {
                a.uid = 0;
            }
            if a.gid == gid {
                a.gid = 0;
            }
            a
        })
    }
    fn read_at(&mut self, rel: &str, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read_at(rel, off, buf)
    }
    fn readdir(&mut self, rel: &str) -> io::Result<Vec<DirEntry>> {
        self.inner.readdir(rel)
    }
    fn attach_pages(&mut self, store: &Arc<dyn PageStore>) {
        self.inner.attach_pages(store);
    }
    fn page_id(&mut self, rel: &str) -> Option<u64> {
        self.inner.page_id(rel)
    }
    fn page_source(&mut self, rel: &str) -> Option<Arc<dyn PageSource>> {
        self.inner.page_source(rel)
    }
    fn attach_quota(&mut self, quota: &Arc<nixvm::limits::Quota>) {
        self.inner.attach_quota(quota);
    }
    fn attach_disk_quota(&mut self, quota: &Arc<nixvm::limits::Quota>) {
        self.inner.attach_disk_quota(quota);
    }
    fn attach_disks(&mut self, disks: &SharedDisks) {
        self.inner.attach_disks(disks);
    }
    fn own_dev(&self) -> Option<u64> {
        self.inner.own_dev()
    }
    fn data_dev(&mut self, rel: &str) -> Option<u64> {
        self.inner.data_dev(rel)
    }
    fn fs_type(&self) -> &'static str {
        self.inner.fs_type()
    }
    fn read_only(&self) -> bool {
        self.inner.read_only()
    }
    fn write_at(&mut self, rel: &str, off: u64, buf: &[u8]) -> io::Result<usize> {
        self.inner.write_at(rel, off, buf)
    }
    fn create(&mut self, rel: &str, mode: u32) -> io::Result<()> {
        self.as_root(&[rel], |fs| fs.create(rel, mode))
    }
    fn mkdir(&mut self, rel: &str, mode: u32) -> io::Result<()> {
        self.as_root(&[rel], |fs| fs.mkdir(rel, mode))
    }
    fn mknod(&mut self, rel: &str, mode: u32) -> io::Result<()> {
        self.as_root(&[rel], |fs| fs.mknod(rel, mode))
    }
    fn unlink(&mut self, rel: &str) -> io::Result<()> {
        self.as_root(&[rel], |fs| fs.unlink(rel))
    }
    fn rmdir(&mut self, rel: &str) -> io::Result<()> {
        self.as_root(&[rel], |fs| fs.rmdir(rel))
    }
    fn truncate(&mut self, rel: &str, len: u64) -> io::Result<()> {
        self.inner.truncate(rel, len)
    }
    fn set_times(&mut self, rel: &str, atime: SetTime, mtime: SetTime) -> io::Result<()> {
        self.inner.set_times(rel, atime, mtime)
    }
    fn set_owner(&mut self, rel: &str, _uid: Option<u32>, _gid: Option<u32>) -> io::Result<()> {
        // The file must exist for chown to succeed.
        if self.inner.stat(rel).is_none() {
            return Err(io::Error::from_raw_os_error(2)); // ENOENT
        }
        Ok(())
    }
    fn set_mode(&mut self, rel: &str, mode: u32) -> io::Result<()> {
        self.inner.set_mode(rel, mode)
    }
    fn symlink(&mut self, target: &str, linkpath: &str) -> io::Result<()> {
        self.as_root(&[linkpath], |fs| fs.symlink(target, linkpath))
    }
    fn readlink(&mut self, rel: &str) -> io::Result<String> {
        self.inner.readlink(rel)
    }
    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        self.as_root(&[from, to], |fs| fs.rename(from, to))
    }
    fn link(&mut self, old_rel: &str, new_rel: &str) -> io::Result<()> {
        self.as_root(&[new_rel], |fs| fs.link(old_rel, new_rel))
    }
    fn allocate(&mut self, rel: &str, off: u64, len: u64) -> io::Result<()> {
        self.inner.allocate(rel, off, len)
    }
    fn punch_hole(&mut self, rel: &str, off: u64, len: u64) -> io::Result<()> {
        self.inner.punch_hole(rel, off, len)
    }
    fn seek_data(&mut self, rel: &str, off: u64, size: u64, hole: bool) -> io::Result<u64> {
        self.inner.seek_data(rel, off, size, hole)
    }
    fn check_write(&mut self, rel: &str) -> io::Result<()> {
        self.inner.check_write(rel)
    }
    fn getxattr(&mut self, rel: &str, name: &str) -> io::Result<Vec<u8>> {
        self.inner.getxattr(rel, name)
    }
    fn setxattr(&mut self, rel: &str, name: &str, value: &[u8]) -> io::Result<()> {
        self.inner.setxattr(rel, name, value)
    }
    fn listxattr(&mut self, rel: &str) -> io::Result<Vec<String>> {
        self.inner.listxattr(rel)
    }
    fn removexattr(&mut self, rel: &str, name: &str) -> io::Result<()> {
        self.inner.removexattr(rel, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nixvm::fs::TmpFs;

    #[test]
    fn host_owner_shows_as_root_and_chown_is_accepted() {
        let mut fs = OwnerMap::new(TmpFs::new(), 0, 0);
        fs.create("f", 0o644).unwrap();
        assert_eq!(fs.stat("f").unwrap().uid, 0);
        fs.set_owner("f", Some(33), Some(33)).unwrap();
        assert!(fs.set_owner("missing", Some(1), None).is_err());
        fs.symlink("f", "l").unwrap();
        assert_eq!(fs.readlink("l").unwrap(), "f");
    }

    #[test]
    fn parents() {
        assert_eq!(parent("a/b/c"), "a/b");
        assert_eq!(parent("a/b/"), "a");
        assert_eq!(parent("a"), "");
    }

    /// Root writes in a read-only directory; its mode is kept.
    #[test]
    fn read_only_directories_are_writable_as_root() {
        use nixvm::fs::Passthrough;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("apkg-ownmap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ro")).unwrap();
        let meta = std::fs::metadata(&dir).unwrap();
        let mut fs = OwnerMap::new(Passthrough::new(&dir), meta.uid(), meta.gid());
        fs.create("ro/old", 0o644).unwrap();
        fs.set_mode("ro", 0o555).unwrap();
        let ro_mode = || {
            std::fs::metadata(dir.join("ro"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        if fs.inner.create("ro/probe", 0o644).is_ok() {
            // Running as real root: nothing to emulate.
            std::fs::set_permissions(dir.join("ro"), PermissionsExt::from_mode(0o755)).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        fs.create("ro/new", 0o644).unwrap();
        fs.mkdir("ro/sub", 0o755).unwrap();
        fs.rename("ro/new", "ro/sub/moved").unwrap();
        fs.unlink("ro/old").unwrap();
        assert_eq!(ro_mode(), 0o555);
        assert!(dir.join("ro/sub/moved").exists());
        std::fs::set_permissions(dir.join("ro"), PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
