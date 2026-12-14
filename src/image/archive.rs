//! Package a staged directory without running the compressor on an emulated
//! CPU. Both inputs and outputs are guest disk paths. No host tools or host
//! package database are used.
use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};

use fstool::block::FileBackend;
use fstool::fs::squashfs::{Compression, EntryMeta, FormatOpts, Squashfs};
use fstool::fs::{EntryKind, FileSource};

use super::Image;

struct Reader {
    image: Image,
    path: String,
    size: u64,
    offset: u64,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.image.read_at(&self.path, self.offset, buf)?;
        self.offset += n as u64;
        Ok(n)
    }
}

impl Seek for Reader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.offset = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => self.offset.checked_add_signed(delta),
            SeekFrom::End(delta) => self.size.checked_add_signed(delta),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.offset)
    }
}

impl Image {
    pub(crate) fn squash(&self, root: &str, output: &str, epoch: u64) -> io::Result<()> {
        let dir = self.path().parent().ok_or(io::ErrorKind::InvalidInput)?;
        let (temp, file) = crate::fetch::Pending::new(dir)?;
        // Sparse workspace for the writer. The guest disk size bounds it.
        file.set_len(self.path().metadata()?.len())?;
        let mut dev = FileBackend::open(&temp.0).map_err(io::Error::other)?;
        let mut opts = FormatOpts::default();
        opts.compression = Compression::Gzip;
        let mut fs = Squashfs::format(&mut dev, &opts).map_err(io::Error::other)?;
        let mut links = BTreeMap::<u32, String>::new();
        let mut paths = vec![String::new()];
        while let Some(rel) = paths.pop() {
            let path = format!("{root}{rel}");
            let dest = if rel.is_empty() { "/" } else { rel.as_str() };
            let attr = self
                .lock()
                .attrs(&path)
                .ok_or_else(|| io::Error::other(format!("cannot stat {path}")))?;
            let meta = EntryMeta {
                mode: attr.mode & 0o7777,
                mtime: u64::from(attr.mtime).min(epoch) as u32,
                ..EntryMeta::default()
            };
            if attr.kind != EntryKind::Dir && attr.nlink > 1 && attr.inode != 0 {
                if let Some(first) = links.get(&attr.inode) {
                    fs.create_hardlink(&mut dev, first, dest)
                        .map_err(io::Error::other)?;
                    continue;
                }
                links.insert(attr.inode, rel.clone());
            }
            match attr.kind {
                EntryKind::Dir => {
                    for (name, _) in self.read_dir(&path)?.into_iter().rev() {
                        paths.push(format!("{rel}/{name}"));
                    }
                    fs.create_dir(&mut dev, dest, meta, vec![])
                }
                EntryKind::Symlink => {
                    fs.create_symlink(&mut dev, dest, &self.readlink(&path)?, meta, vec![])
                }
                EntryKind::Regular => {
                    let source = FileSource::Reader {
                        reader: Box::new(Reader {
                            image: self.clone(),
                            path,
                            size: attr.size,
                            offset: 0,
                        }),
                        len: attr.size,
                    };
                    fs.create_file(&mut dev, dest, source, meta, vec![])
                }
                _ => {
                    return Err(io::Error::other(format!(
                        "unsupported bootstrap archive entry: {path}"
                    )));
                }
            }
            .map_err(io::Error::other)?;
        }
        fs.flush(&mut dev).map_err(io::Error::other)?;
        drop(dev);
        file.set_len(fs.total_bytes())?;
        self.copy_in(&temp.0, output)
    }
}
