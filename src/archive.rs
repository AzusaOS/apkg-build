//! Inspect exported SquashFS packages in place, without mounting or extracting them.
mod compare;
pub use compare::{Change, Comparison, compare, compare_reports};

use fstool::block::{BlockDevice, FileBackend};
use fstool::fs::{EntryKind, squashfs::Squashfs};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Seek};
use std::path::{Path, PathBuf};

/// List direct children of a directory ending in `.squashfs`, in filename order.
/// Empty directories yield an empty list. Does not open or verify the archives.
pub fn files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let err = |e| format!("{}: {e}", dir.display());
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(err)? {
        let file = entry.map_err(err)?.path();
        if file.extension().is_some_and(|ext| ext == "squashfs") {
            paths.push(file);
        }
    }
    paths.sort();
    Ok(paths)
}

/// A package fingerprint and optionally its directory tree.
#[derive(Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Report {
    pub path: PathBuf,
    /// Actual file length including padding.
    pub size: u64,
    /// Bytes used by SquashFS.
    pub used: u64,
    pub compression: String,
    pub block_size: u32,
    pub sha256: String,
    /// True when every regular file was read and its size checked.
    pub verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entries: Option<Vec<Entry>>,
}

// A kind comes from our static vocabulary, never a borrow from JSON.
// The alias prevents Serde from inferring a borrow of the input.
type KindName = &'static str;

/// One archive path. Hard links share an inode number and digest.
#[derive(Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Entry {
    pub path: String,
    #[serde(deserialize_with = "read_kind")]
    pub kind: KindName,
    pub inode: u32,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u32,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Only present for regular files when verification was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// SHA-256 of each extended attribute value, when present and verified.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub xattrs: BTreeMap<String, String>,
}

fn read_kind<'de, D: serde::Deserializer<'de>>(d: D) -> Result<&'static str, D::Error> {
    let name = String::deserialize(d)?;
    const KINDS: &[&str] = &[
        "dir", "file", "symlink", "fifo", "socket", "block", "char", "unknown",
    ];
    KINDS
        .iter()
        .copied()
        .find(|&k| k == name)
        .ok_or_else(|| serde::de::Error::unknown_variant(&name, KINDS))
}

pub(crate) fn open(path: &Path) -> Result<(FileBackend, Squashfs), String> {
    let err = |e| format!("invalid SquashFS {}: {e}", path.display());
    let mut dev = FileBackend::open_read_only(path).map_err(err)?;
    let fs = Squashfs::open(&mut dev).map_err(err)?;
    let size = dev.total_size();
    if !(96..=size).contains(&fs.total_bytes()) {
        return Err(format!(
            "invalid SquashFS {}: expected {} bytes, found {size}",
            path.display(),
            fs.total_bytes()
        ));
    }
    Ok((dev, fs))
}

/// Fingerprint an archive, optionally returning the complete sorted file
/// list and/or reading every regular file. Symlinks are never followed.
/// Verification checks readability. Compare the reported SHA-256 against
/// a trusted digest to establish that the bytes are the intended ones.
///
/// # Errors
/// The file is inaccessible, malformed or a requested read failed.
pub fn inspect(path: &Path, list: bool, verify: bool) -> Result<Report, String> {
    let (mut dev, fs) = open(path)?;
    let entries = if list || verify {
        scan(&mut dev, &fs, list, verify).map_err(|e| format!("{}: {e}", path.display()))?
    } else {
        fs.list_path(&mut dev, "/")
            .map_err(|e| format!("invalid SquashFS {}: {e}", path.display()))?;
        None
    };
    let mut report = fingerprint(path, &mut dev, &fs)?;
    report.entries = entries;
    report.verified = verify;
    Ok(report)
}

fn fingerprint(path: &Path, dev: &mut FileBackend, fs: &Squashfs) -> Result<Report, String> {
    let err = |e| format!("{}: {e}", path.display());
    let mut hash = Sha256::new();
    dev.rewind().map_err(err)?;
    let size = io::copy(dev, &mut hash).map_err(err)?;
    if size != dev.total_size() {
        return Err(format!("{}: archive length changed", path.display()));
    }
    Ok(Report {
        path: path.to_owned(),
        size,
        used: fs.total_bytes(),
        block_size: fs.block_size(),
        compression: format!("{:?}", fs.compression()).to_ascii_lowercase(),
        sha256: hex::encode(hash.finalize()),
        verified: false,
        entries: None,
    })
}

/// Run [`inspect`] on a batch of files using up to `jobs` workers (1–16).
/// Returns one result per path, including errors, in input order.
pub fn inspect_many(
    paths: &[PathBuf],
    list: bool,
    verify: bool,
    jobs: usize,
) -> Vec<Result<Report, String>> {
    crate::parallel::map(
        paths,
        jobs,
        |path| path.metadata().map_or(0, |m| m.len()),
        |path| inspect(path, list, verify),
    )
}

fn scan(
    dev: &mut dyn BlockDevice,
    fs: &Squashfs,
    list: bool,
    verify: bool,
) -> Result<Option<Vec<Entry>>, String> {
    let mut pending = vec![(String::from("/"), fs.root_ref())];
    let mut dirs = HashSet::new();
    let mut hashes = HashMap::new();
    let mut entries = list.then(Vec::new);
    while let Some((path, reference)) = pending.pop() {
        let err = |e| format!("{path}: {e}");
        let meta = fs.inode_meta_by_ref(dev, reference).map_err(err)?;
        let mut xattrs = BTreeMap::new();
        if verify && meta.xattr_index != u32::MAX {
            for attr in fs.read_xattrs_by_ref(dev, reference).map_err(err)? {
                if list {
                    let digest = hex::encode(Sha256::digest(&attr.value));
                    if xattrs.insert(attr.key, digest).is_some() {
                        return Err(format!("{path}: repeated extended attribute"));
                    }
                }
            }
        }
        let mut target = None;
        let mut sha256 = None;
        let kind = match meta.kind {
            EntryKind::Dir => {
                if !dirs.insert(reference) {
                    return Err(format!("{path}: repeated directory inode"));
                }
                for entry in fs.list_by_ref(dev, reference).map_err(err)? {
                    let child = format!("{}/{}", path.trim_end_matches('/'), entry.name);
                    pending.push((child, entry.inode_ref));
                }
                "dir"
            }
            EntryKind::Regular => {
                if verify {
                    let digest = match hashes.entry(reference) {
                        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                        std::collections::hash_map::Entry::Vacant(e) => {
                            let mut file = fs
                                .open_file_read_handle_by_ref(&mut *dev, reference)
                                .map_err(err)?;
                            // Always read the data, but only compute a per-file
                            // digest when it will be included in the report.
                            let mut hash = list.then(Sha256::new);
                            let size = match &mut hash {
                                Some(hash) => io::copy(&mut file, hash),
                                None => io::copy(&mut file, &mut io::sink()),
                            }
                            .map_err(|e| format!("{path}: {e}"))?;
                            if size != meta.file_size {
                                return Err(format!(
                                    "{path}: read {size} bytes, expected {}",
                                    meta.file_size
                                ));
                            }
                            e.insert(hash.map(|hash| hex::encode(hash.finalize())))
                        }
                    };
                    sha256.clone_from(digest);
                }
                "file"
            }
            EntryKind::Symlink => {
                target = Some(fs.read_symlink_by_ref(dev, reference).map_err(err)?);
                "symlink"
            }
            EntryKind::Fifo => "fifo",
            EntryKind::Socket => "socket",
            EntryKind::Block => "block",
            EntryKind::Char => "char",
            _ => "unknown",
        };
        if let Some(entries) = &mut entries {
            entries.push(Entry {
                path,
                kind,
                inode: meta.inode_number,
                mode: meta.mode & 0o7777,
                uid: meta.uid,
                gid: meta.gid,
                mtime: meta.mtime,
                size: meta.file_size,
                target,
                sha256,
                xattrs,
            });
        }
    }
    if let Some(entries) = &mut entries {
        entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    }
    Ok(entries)
}
