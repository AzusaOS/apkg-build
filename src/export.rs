//! Copy and check every member before replacing any package. Readers see
//! complete files, and cooperating builds serialize just the commit step.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use fstool::block::FileBackend;
use fstool::fs::squashfs::Squashfs;

use crate::image::Image;
use crate::{Settings, info};

pub(crate) fn check_archive(path: &Path) -> Result<(), String> {
    let err = |e| format!("invalid SquashFS {}: {e}", path.display());
    let mut dev = FileBackend::open_read_only(path).map_err(err)?;
    let fs = Squashfs::open(&mut dev).map_err(err)?;
    let size = path
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?
        .len();
    if !(96..=size).contains(&fs.total_bytes()) {
        return Err(format!(
            "invalid SquashFS {}: expected {} bytes, found {size}",
            path.display(),
            fs.total_bytes()
        ));
    }
    // Opening reads just the superblock. Exercise the directory tables too.
    fs.list_path(&mut dev, "/").map_err(err)?;
    Ok(())
}

struct Staging {
    dir: PathBuf,
    keep: bool,
}

impl Staging {
    fn new(root: &Path) -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = root.join(format!(".apkg-export-{}-{id}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => return Ok(Self { dir, keep: false }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    // Keep a link to each previous file until the last rename succeeds.
    fn commit(&mut self, paths: &[PathBuf]) -> Result<(), String> {
        let mut backups = Vec::with_capacity(paths.len());
        for (n, dest) in paths.iter().enumerate() {
            let backup = self.dir.join(format!("previous-{n}"));
            let err = |e| format!("{}: {e}", dest.display());
            match fs::symlink_metadata(dest) {
                Ok(m) if m.is_file() => {
                    fs::hard_link(dest, &backup).map_err(err)?;
                    backups.push(Some(backup));
                }
                Ok(_) => return Err(format!("{} is not a regular file", dest.display())),
                Err(e) if e.kind() == io::ErrorKind::NotFound => backups.push(None),
                Err(e) => return Err(err(e)),
            }
        }
        for (n, dest) in paths.iter().enumerate() {
            if let Err(e) = fs::rename(self.dir.join(n.to_string()), dest) {
                let mut error = format!("{}: {e}", dest.display());
                for (path, backup) in paths[..n].iter().zip(&backups).rev() {
                    let result = match backup {
                        Some(old) => fs::rename(old, path),
                        None => fs::remove_file(path),
                    };
                    if let Err(e) = result {
                        self.keep = true;
                        error.push_str(&format!(
                            ", restoring {}: {e} (saved files at {})",
                            path.display(),
                            self.dir.display()
                        ));
                    }
                }
                return Err(error);
            }
        }
        Ok(())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.keep
            && let Err(e) = fs::remove_dir_all(&self.dir)
        {
            info!("Removing {}: {e}", self.dir.display());
        }
    }
}

pub(crate) fn export(
    image: &Image,
    made: &[String],
    settings: &Settings,
) -> Result<Vec<PathBuf>, String> {
    if made.is_empty() {
        if !settings.allow_empty || settings.strict {
            return Err("build did not produce any matching .squashfs packages".into());
        }
        info!("No packages produced (--allow-empty)");
        return Ok(Vec::new());
    }
    let root = &settings.out_dir;
    let err = |e| format!("{}: {e}", root.display());
    let mut staging = Staging::new(root).map_err(err)?;
    let mut out = Vec::with_capacity(made.len());
    for (n, p) in made.iter().enumerate() {
        let name = p.rsplit('/').next().unwrap_or(p);
        let dest = root.join(name);
        let staged = staging.dir.join(n.to_string());
        image
            .copy_out(p, &staged)
            .map_err(|e| format!("{}: {e}", dest.display()))?;
        check_archive(&staged).map_err(|e| format!("{name}: {e}"))?;
        out.push(dest);
    }
    let lock = fs::File::open(root).map_err(err)?;
    lock.lock().map_err(err)?;
    staging.commit(&out)?;
    if settings.stage.is_none() {
        for path in &out {
            crate::finalize::publish_unsigned(path);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_commit_restores_existing_files_and_removes_new_ones() {
        let root = Staging::new(&std::env::temp_dir()).unwrap();
        let mut staging = Staging::new(&root.dir).unwrap();
        let paths = ["core", "dev", "doc"].map(|id| root.dir.join(id));
        fs::write(&paths[0], b"previous").unwrap();
        for n in 0..2 {
            fs::write(staging.dir.join(n.to_string()), b"new").unwrap();
        }
        // An error on the third rename must undo both earlier renames.
        assert!(staging.commit(&paths).is_err());
        assert_eq!(fs::read(&paths[0]).unwrap(), b"previous");
        assert!(!paths[1].exists());
        assert!(!staging.keep);
    }
}
