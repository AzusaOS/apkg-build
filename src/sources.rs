//! Source downloads are shared by content. A first-use lookup must also
//! match the package and URL, even if a legacy file has the same name.
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

use crate::recipe::{FileInfo, Metadata, Package, write_atomic};
use crate::{Settings, fetch, info, util};

pub(crate) struct Source {
    pub path: PathBuf,
    pub info: FileInfo,
}

fn valid_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn validate_hashes(meta: &Metadata) -> Result<(), String> {
    for (name, file) in &meta.files {
        for (algorithm, value) in &file.hashes {
            let len = match algorithm.as_str() {
                "sha1" => 40,
                "sha256" | "sha3-256" => 64,
                _ => continue,
            };
            if value.len() != len || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!(
                    "{name}: invalid {algorithm} digest, expected {len} hexadecimal characters (use refresh-hashes to repair recorded hashes)"
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn require_hash(name: &str, known: Option<&FileInfo>) -> Result<(), String> {
    if known.is_some_and(|f| {
        ["sha256", "sha3-256"]
            .iter()
            .any(|k| f.hashes.get(*k).is_some_and(|h| valid_digest(h)))
    }) {
        Ok(())
    } else {
        Err(format!(
            "{name}: strict checks and uploads require a recorded SHA-256 or SHA3-256 digest"
        ))
    }
}

pub(crate) fn verify(
    path: &Path,
    name: &str,
    expected: Option<&FileInfo>,
    populate: bool,
) -> Result<FileInfo, String> {
    let size = fs::metadata(path)
        .map_err(|e| format!("{name}: {e}"))?
        .len();
    if let Some(old) = expected
        && old.size != size
    {
        return Err(format!("{name}: size {size}, expected {}", old.size));
    }
    let mut record = expected.cloned().unwrap_or_default();
    record.size = size;
    let required = |key: &str| populate || record.hashes.contains_key(key);
    for (algorithm, digest) in
        fetch::hash_file(path, required).map_err(|e| format!("{name}: {e}"))?
    {
        if let Some(old) = record.hashes.get(algorithm) {
            if !old.eq_ignore_ascii_case(&digest) {
                return Err(format!("{name}: {algorithm} mismatch"));
            }
        } else {
            record.hashes.insert(algorithm.to_owned(), digest);
        }
    }
    if populate {
        record.added.get_or_insert_with(util::rfc3339_now);
    }
    Ok(record)
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Mode {
    /// Record all supported hashes on non-strict builds and fetches.
    Normal,
    /// Verify recorded digests and the cache key without populating metadata.
    Check,
    /// Request the upstream URL, bypassing the cache and mirrors.
    Refresh,
}

pub(crate) struct Cache<'a> {
    pub pkg: &'a Package,
    pub settings: &'a Settings,
    pub mode: Mode,
}

fn upload_aws(path: &Path, target: &str) -> Result<(), String> {
    let status = std::process::Command::new("aws")
        .args(["s3", "cp"])
        .arg(path)
        .arg(target)
        .status()
        .map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(status.to_string())
    }
}

impl Cache<'_> {
    fn index(&self, url: &str, name: &str) -> PathBuf {
        let key = format!("{}\0{url}\0{name}", self.pkg.full_name);
        self.settings
            .cache_dir
            .join("distfiles/by-url")
            .join(hex::encode(Sha256::digest(key)))
    }

    pub fn obtain(
        &self,
        url: &str,
        name: &str,
        known: Option<&FileInfo>,
    ) -> Result<Source, String> {
        self.obtain_with(url, name, known, fetch::download_to)
    }

    fn obtain_with(
        &self,
        url: &str,
        name: &str,
        known: Option<&FileInfo>,
        download: impl FnMut(&str, &mut fs::File) -> Result<(), String>,
    ) -> Result<Source, String> {
        self.obtain_with_upload(url, name, known, download, upload_aws)
    }

    fn obtain_with_upload(
        &self,
        url: &str,
        name: &str,
        known: Option<&FileInfo>,
        download: impl FnMut(&str, &mut fs::File) -> Result<(), String>,
        upload: impl FnOnce(&Path, &str) -> Result<(), String>,
    ) -> Result<Source, String> {
        if !self.settings.upload_sources || self.mode == Mode::Refresh {
            return self.acquire(url, name, known, download, |_| Ok(()));
        }
        if self.settings.offline {
            return Err("cannot upload sources offline".into());
        }
        let target = format!("s3://azusa-pkg/src/main/{}/{name}", self.pkg.full_name);
        let pending = self.settings.cache_dir.join("distfiles/pending-uploads");
        let marker = |sha: &str| {
            let key = format!("{target}\0{}", sha.to_ascii_lowercase());
            pending.join(hex::encode(Sha256::digest(key)))
        };
        let source = self.acquire(url, name, known, download, |sha| {
            // Record intent before the object can be returned as a cache hit.
            fs::create_dir_all(&pending)
                .and_then(|()| write_atomic(&marker(sha), target.as_bytes()))
                .map_err(|e| format!("recording upload for {name}: {e}"))
        })?;
        let path = marker(&source.info.hashes["sha256"]);
        if path
            .try_exists()
            .map_err(|e| format!("{}: {e}", path.display()))?
        {
            upload(&source.path, &target).map_err(|e| format!("uploading {name}: {e}"))?;
            if let Err(e) = fs::remove_file(&path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(format!("clearing upload for {name}: {e}"));
            }
        }
        Ok(source)
    }

    fn acquire(
        &self,
        url: &str,
        name: &str,
        known: Option<&FileInfo>,
        mut download: impl FnMut(&str, &mut fs::File) -> Result<(), String>,
        mut fallback: impl FnMut(&str) -> Result<(), String>,
    ) -> Result<Source, String> {
        if self.settings.strict || self.settings.upload_sources {
            require_hash(name, known)?;
        }
        let cache = self.settings.cache_dir.join("distfiles");
        let store = cache.join("sha256");
        let index = self.index(url, name);
        let mut failures = Vec::new();
        // Strict mode never writes metadata. Verify every recorded digest,
        // but don't compute additional hashes that would just be discarded.
        let populate = !self.settings.strict && self.mode != Mode::Check;
        if self.mode != Mode::Refresh {
            if let Some(dir) = &self.settings.distfiles {
                let path = dir.join(name);
                if path.is_file() {
                    require_hash(name, known)?;
                    let info = verify(&path, name, known, populate)
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                    return Ok(Source { path, info });
                }
            }
            let expected = known.and_then(|i| i.hashes.get("sha256")).cloned();
            let digest = expected.or_else(|| fs::read_to_string(&index).ok());
            if let Some(hex) = digest.filter(|s| valid_digest(s)) {
                let path = store.join(hex.to_ascii_lowercase());
                if path.is_file() {
                    match verify(&path, name, known, populate) {
                        Ok(record) if record.hashes["sha256"].eq_ignore_ascii_case(&hex) => {
                            return Ok(Source { path, info: record });
                        }
                        Ok(_) => failures.push(format!("{}: corrupt cache entry", path.display())),
                        Err(e) => failures.push(e),
                    }
                }
            }
            // Old installs had one global filename namespace. Reuse only
            // when a recorded hash proves the bytes belong to this recipe.
            let legacy = cache.join(name);
            if legacy.is_file()
                && known.is_some_and(|f| {
                    ["sha1", "sha256", "sha3-256"]
                        .iter()
                        .any(|k| f.hashes.contains_key(*k))
                })
            {
                match verify(&legacy, name, known, populate) {
                    Ok(info) => return Ok(Source { path: legacy, info }),
                    Err(e) => failures.push(e),
                }
            }
        }
        if self.settings.offline {
            failures.push(format!(
                "{name}: no verified cached source available offline"
            ));
            return Err(failures.join(", "));
        }
        fs::create_dir_all(&store).map_err(|e| format!("{}: {e}", store.display()))?;
        let mirror = format!(
            "https://pkg.azusa.jp/src/main/{}/{}",
            self.pkg.full_name,
            name.replace('+', "%2B")
        );
        let urls = if self.mode == Mode::Refresh || self.settings.stage.is_some() {
            vec![url.to_string()]
        } else {
            let mut urls = vec![mirror, url.to_string()];
            urls.extend(fetch::gentoo_mirrors(name));
            urls
        };
        for (n, candidate) in urls.iter().enumerate() {
            let (pending, mut file) =
                fetch::Pending::new(&store).map_err(|e| format!("{name}: {e}"))?;
            let checked = download(candidate, &mut file).and_then(|()| {
                verify(
                    &pending.0,
                    name,
                    if self.mode == Mode::Refresh {
                        None
                    } else {
                        known
                    },
                    populate,
                )
            });
            let mut info = match checked {
                Ok(record) => record,
                Err(e) => {
                    failures.push(format!("{candidate}: {e}"));
                    continue;
                }
            };
            if self.mode == Mode::Refresh
                && let Some(old) = known
                && old.hashes.get("sha256") == info.hashes.get("sha256")
            {
                info.added.clone_from(&old.added);
            }
            let digest = info.hashes["sha256"].to_ascii_lowercase();
            if n > 0 {
                fallback(&digest)?;
            }
            let path = store.join(&digest);
            fs::rename(&pending.0, &path).map_err(|e| format!("{}: {e}", path.display()))?;
            fs::create_dir_all(index.parent().unwrap()).map_err(|e| e.to_string())?;
            write_atomic(&index, digest.as_bytes())
                .map_err(|e| format!("{}: {e}", index.display()))?;
            return Ok(Source { path, info });
        }
        Err(format!("could not obtain {name}: {}", failures.join("\n")))
    }
}

/// Re-read under the writer lock to avoid losing a concurrent build's edits.
/// Conflicting bytes for a single filename require a deliberate refresh.
pub(crate) fn commit(
    pkg: &Package,
    before: &Metadata,
    changes: Metadata,
) -> Result<Metadata, String> {
    if changes
        .files
        .iter()
        .all(|(k, v)| before.files.get(k) == Some(v))
    {
        return Ok(before.clone());
    }
    let _lock = pkg
        .lock()
        .map_err(|e| format!("locking {}: {e}", pkg.full_name))?;
    let mut current = pkg.read_metadata()?;
    for (key, value) in changes.files {
        let old = current.files.get(&key);
        if old != before.files.get(&key) {
            if old.is_some_and(|o| o.size == value.size && o.hashes == value.hashes) {
                continue;
            }
            return Err(format!(
                "{key}: metadata changed during download, retry the build"
            ));
        }
        if old != Some(&value) {
            info!("Recording {key} ({})", value.hashes["sha256"]);
            current.files.insert(key, value);
        }
    }
    pkg.save_metadata(&current)
        .map_err(|e| format!("saving metadata: {e}"))?;
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture {
        settings: Settings,
        pkg: Package,
    }

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "apkg-src-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            let mut settings = Settings::new("amd64");
            settings.cache_dir = dir.clone();
            let pkg = Package {
                full_name: "demo/test".into(),
                dir,
            };
            Self { settings, pkg }
        }
        fn cache(&self) -> Cache<'_> {
            Cache {
                pkg: &self.pkg,
                settings: &self.settings,
                mode: Mode::Normal,
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.pkg.dir);
        }
    }

    #[test]
    fn first_use_is_scoped_and_legacy_requires_proof() {
        let mut f = Fixture::new();
        let old = f.pkg.dir.join("distfiles/test");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, b"legacy").unwrap();
        let known = verify(&old, "test", None, true).unwrap();
        f.settings.offline = true;
        assert!(f.cache().obtain("one", "test", None).is_err());
        assert_eq!(
            f.cache().obtain("one", "test", Some(&known)).unwrap().path,
            old
        );
        f.settings.offline = false;
        let fresh = f
            .cache()
            .obtain_with("one", "test", None, |_, out| {
                out.write_all(b"first").unwrap();
                Ok(())
            })
            .unwrap();
        f.settings.offline = true;
        assert_eq!(
            f.cache().obtain("one", "test", None).unwrap().path,
            fresh.path
        );
        assert!(f.cache().obtain("two", "test", None).is_err());
        f.pkg.full_name = "demo/second".into();
        assert!(f.cache().obtain("one", "test", None).is_err());
        assert_eq!(
            f.cache()
                .obtain("two", "test", Some(&fresh.info))
                .unwrap()
                .path,
            fresh.path
        );
    }

    #[test]
    fn verification_checks_all_expected_hashes_even_when_not_populating() {
        let f = Fixture::new();
        let path = f.pkg.dir.join("seed");
        fs::write(&path, b"example").unwrap();
        let mut record = verify(&path, "test", None, true).unwrap();
        for algorithm in ["sha1", "sha3-256", "sha256"] {
            let digest = record.hashes[algorithm].clone();
            record
                .hashes
                .insert(algorithm.into(), "0".repeat(digest.len()));
            let err = verify(&path, "test", Some(&record), false).unwrap_err();
            assert!(err.contains(&format!("{algorithm} mismatch")), "{err}");
            record.hashes.insert(algorithm.into(), digest);
        }
        record.hashes.retain(|k, _| k == "sha256");
        assert!(record.added.is_some());
        let strict = verify(&path, "test", Some(&record), false).unwrap();
        assert_eq!(strict, record);
        record.added = None;
        assert_eq!(verify(&path, "test", Some(&record), false).unwrap(), record);
        assert_eq!(
            verify(&path, "test", Some(&record), true)
                .unwrap()
                .hashes
                .len(),
            3
        );
    }

    #[test]
    fn retry_upload_for_the_same_destination_and_bytes_only() {
        let mut f = Fixture::new();
        let seed = f.pkg.dir.join("seed");
        fs::write(&seed, b"source").unwrap();
        let expected = verify(&seed, "test", None, true).unwrap();
        f.settings.upload_sources = true;
        let fail = f.cache().obtain_with_upload(
            "url",
            "test",
            Some(&expected),
            |url, out| {
                if url != "url" {
                    return Err("mirror miss".into());
                }
                out.write_all(b"source").unwrap();
                Ok(())
            },
            |_, _| Err("simulated failure".into()),
        );
        assert!(matches!(fail, Err(e) if e.contains("simulated failure")));
        let cache_hit = |f: &Fixture, name: &str, info: &FileInfo| {
            f.cache()
                .obtain_with_upload(
                    "url",
                    name,
                    Some(info),
                    |_, _| panic!("download"),
                    |_, _| panic!("upload"),
                )
                .unwrap();
        };
        f.settings.upload_sources = false;
        cache_hit(&f, "test", &expected);
        f.settings.upload_sources = true;
        cache_hit(&f, "other", &expected);
        fs::write(&seed, b"new content").unwrap();
        let other = verify(&seed, "test", None, true).unwrap();
        f.cache()
            .obtain_with_upload(
                "url",
                "test",
                Some(&other),
                |_, out| {
                    out.write_all(b"new content").unwrap();
                    Ok(())
                },
                |_, _| panic!("mirror hit"),
            )
            .unwrap();
        let mut retried = false;
        f.cache()
            .obtain_with_upload(
                "url",
                "test",
                Some(&expected),
                |_, _| panic!("download"),
                |path, target| {
                    assert_eq!(target, "s3://azusa-pkg/src/main/demo/test/test");
                    assert_eq!(fs::read(path).unwrap(), b"source");
                    retried = true;
                    Ok(())
                },
            )
            .unwrap();
        assert!(retried);
        cache_hit(&f, "test", &expected);
    }

    #[test]
    fn invalid_candidate_is_never_published_and_cache_can_recover() {
        let mut f = Fixture::new();
        let seed = f.pkg.dir.join("seed");
        fs::write(&seed, b"good").unwrap();
        let expected = verify(&seed, "test", None, true).unwrap();
        f.settings.strict = true;
        assert!(
            f.cache()
                .obtain_with("url", "test", None, |_, _| panic!())
                .is_err()
        );
        let fetch = || {
            f.cache()
                .obtain_with("url", "test", Some(&expected), |url, out| {
                    out.write_all(if url == "url" { b"good" } else { b"junk" })
                        .unwrap();
                    Ok(())
                })
                .unwrap()
        };
        let first = fetch();
        assert_eq!(fs::read(&first.path).unwrap(), b"good");
        fs::write(&first.path, b"junk").unwrap();
        let second = fetch();
        assert_eq!(fs::read(second.path).unwrap(), b"good");
        assert_eq!(
            fs::read_dir(f.pkg.dir.join("distfiles/sha256"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn refresh_uses_only_upstream_and_metadata_updates_merge() {
        let f = Fixture::new();
        let mut cache = f.cache();
        cache.mode = Mode::Refresh;
        let mut before = Metadata::default();
        let mut next = Metadata::default();
        for name in ["first", "second", "first"] {
            let file = cache
                .obtain_with(name, name, None, |url, out| {
                    assert_eq!(url, name);
                    out.write_all(url.as_bytes()).unwrap();
                    Ok(())
                })
                .unwrap();
            next.files.insert(name.into(), file.info);
            let current = commit(&f.pkg, &before, std::mem::take(&mut next)).unwrap();
            if name == "second" {
                assert_eq!(current.files.len(), 2);
                let mut conflict = current.clone();
                conflict.files.get_mut("first").unwrap().size += 1;
                assert!(commit(&f.pkg, &before, conflict).is_err());
                before = current;
            }
        }
    }
}
