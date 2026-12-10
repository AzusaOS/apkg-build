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
//! It also answers `readlink` of what isn't a symlink with `EINVAL`, as
//! Linux does: glibc's `realpath` reads every path component as a link and
//! takes any other error as fatal, and nixvm's `/pkg/main` (0.0.13) answers
//! `EIO` for a package's directories — which breaks gcc finding `cc1`.

use std::io;
use std::sync::Arc;

use nixvm::fs::blockdev::SharedDisks;
use nixvm::fs::{Attrs, DirEntry, MountFs, NodeKind, PageSource, PageStore, SetTime};

/// `F` with the host user's uid/gid shown as 0, ownership changes accepted
/// without effect, and `readlink` of a non-link `EINVAL`.
#[derive(Debug)]
pub struct OwnerMap<F> {
    inner: F,
    /// The host uid/gid shown as root's, if any.
    owner: Option<(u32, u32)>,
}

impl<F: MountFs> OwnerMap<F> {
    /// `inner`, with files of host `uid`/`gid` shown as root's.
    pub fn new(inner: F, uid: u32, gid: u32) -> Self {
        Self {
            inner,
            owner: Some((uid, gid)),
        }
    }

    /// `inner` with only the `readlink` fix.
    pub fn readlink_fix(inner: F) -> Self {
        Self { inner, owner: None }
    }
}

impl<F: MountFs> MountFs for OwnerMap<F> {
    fn stat(&mut self, rel: &str) -> Option<Attrs> {
        let owner = self.owner;
        self.inner.stat(rel).map(|mut a| {
            if let Some((uid, gid)) = owner {
                if a.uid == uid {
                    a.uid = 0;
                }
                if a.gid == gid {
                    a.gid = 0;
                }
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
        self.inner.create(rel, mode)
    }
    fn mkdir(&mut self, rel: &str, mode: u32) -> io::Result<()> {
        self.inner.mkdir(rel, mode)
    }
    fn mknod(&mut self, rel: &str, mode: u32) -> io::Result<()> {
        self.inner.mknod(rel, mode)
    }
    fn unlink(&mut self, rel: &str) -> io::Result<()> {
        self.inner.unlink(rel)
    }
    fn rmdir(&mut self, rel: &str) -> io::Result<()> {
        self.inner.rmdir(rel)
    }
    fn truncate(&mut self, rel: &str, len: u64) -> io::Result<()> {
        self.inner.truncate(rel, len)
    }
    fn set_times(&mut self, rel: &str, atime: SetTime, mtime: SetTime) -> io::Result<()> {
        self.inner.set_times(rel, atime, mtime)
    }
    fn set_owner(&mut self, rel: &str, uid: Option<u32>, gid: Option<u32>) -> io::Result<()> {
        if self.owner.is_none() {
            return self.inner.set_owner(rel, uid, gid);
        }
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
        self.inner.symlink(target, linkpath)
    }
    fn readlink(&mut self, rel: &str) -> io::Result<String> {
        match self.inner.stat(rel) {
            None => Err(io::Error::from_raw_os_error(2)), // ENOENT
            Some(a) if a.kind != NodeKind::Symlink => Err(io::Error::from_raw_os_error(22)), // EINVAL
            Some(_) => self.inner.readlink(rel),
        }
    }
    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn link(&mut self, old_rel: &str, new_rel: &str) -> io::Result<()> {
        self.inner.link(old_rel, new_rel)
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
        fs.mkdir("d", 0o755).unwrap();
        assert_eq!(fs.readlink("d").unwrap_err().raw_os_error(), Some(22));
        fs.symlink("f", "l").unwrap();
        assert_eq!(fs.readlink("l").unwrap(), "f");
    }
}
