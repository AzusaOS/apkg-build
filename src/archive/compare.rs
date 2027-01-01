//! Compare package trees without unpacking them.
use super::{Entry, Report, inspect};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

/// Verified archive summaries (without their full listings) and path differences.
/// A missing summary denotes an added or removed package.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct Comparison {
    pub before: Option<Report>,
    pub after: Option<Report>,
    /// Both archives exist and have the same SHA-256.
    pub byte_identical: bool,
    /// Both archives exist and all compared tree properties match.
    pub equivalent: bool,
    pub changes: Vec<Change>,
}

/// One added, removed or modified path in a pair of packages.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct Change {
    pub path: String,
    pub fields: Vec<&'static str>,
}

/// Compare two SquashFS files or two directories of packages by filename.
/// Hash every archive and verify each distinct payload in a pair once.
/// Ignore packing order and compression.
/// Compare file data, kinds, modes, ownership, hard links, symlink targets,
/// extended attributes and, unless `ignore_mtime`, modification times.
/// Directory pairs are processed by up to `jobs` workers (1–16).
///
/// # Errors
/// Invalid inputs, unreadable files, or trees containing device nodes whose
/// major and minor numbers cannot be compared.
pub fn compare(
    before: &Path,
    after: &Path,
    ignore_mtime: bool,
    jobs: usize,
) -> Result<Vec<Comparison>, String> {
    let mut pairs = Vec::new();
    match (before.is_dir(), after.is_dir()) {
        (false, false) => pairs.push([Some(before.to_owned()), Some(after.to_owned())]),
        (true, true) => {
            let mut by_name = BTreeMap::new();
            for (index, dir) in [before, after].into_iter().enumerate() {
                for path in super::files(dir)? {
                    let name = path.file_name().unwrap().to_owned();
                    by_name.entry(name).or_insert([None, None])[index] = Some(path);
                }
            }
            if by_name.is_empty() {
                return Err("neither directory contains .squashfs files".into());
            }
            pairs.extend(by_name.into_values());
        }
        _ => return Err("compare requires two files or two directories".into()),
    }
    crate::parallel::try_map(
        &pairs,
        jobs,
        |pair| {
            pair.iter()
                .flatten()
                .filter_map(|p| p.metadata().ok())
                .map(|m| m.len())
                .max()
                .unwrap_or(0)
        },
        |[before, after]| compare_pair(before.as_deref(), after.as_deref(), ignore_mtime),
    )
}

fn compare_pair(
    before: Option<&Path>,
    after: Option<&Path>,
    ignore_mtime: bool,
) -> Result<Comparison, String> {
    let before = before.map(|path| inspect(path, true, true)).transpose()?;
    let after = if let Some(path) = after {
        let (mut dev, fs) = super::open(path)?;
        let mut report = super::fingerprint(path, &mut dev, &fs)?;
        // Read from the same open file even if a build replaces the path.
        // The verified left tree covers both sides of a byte-identical pair.
        if !before.as_ref().is_some_and(|r| r.sha256 == report.sha256) {
            report.entries = super::scan(&mut dev, &fs, true, true)
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        report.verified = true;
        Some(report)
    } else {
        None
    };
    compare_verified(before, after, ignore_mtime)
}

/// Compare two sets of trusted inventories from `archive --list --verify --json`.
/// Pair archives by filename, even for one-element sets. No paths are opened.
/// Reports describe the bytes at the time of inspection.
///
/// # Errors
/// An inventory is incomplete, contains duplicate filenames or unsupported
/// entries, or both sets are empty.
pub fn compare_reports(
    before: Vec<Report>,
    after: Vec<Report>,
    ignore_mtime: bool,
) -> Result<Vec<Comparison>, String> {
    let mut pairs = BTreeMap::new();
    for (index, reports) in [before, after].into_iter().enumerate() {
        for report in reports {
            let name = report
                .path
                .file_name()
                .ok_or_else(|| format!("invalid archive path: {}", report.path.display()))?
                .to_owned();
            let pair = pairs.entry(name.clone()).or_insert([None, None]);
            if pair[index].is_some() {
                return Err(format!(
                    "duplicate inventory filename: {}",
                    name.to_string_lossy()
                ));
            }
            check_inventory(&report).map_err(|e| format!("{}: {e}", report.path.display()))?;
            pair[index] = Some(report);
        }
    }
    if pairs.is_empty() {
        return Err("both inventories are empty".into());
    }
    pairs
        .into_values()
        .map(|[a, b]| compare_verified(a, b, ignore_mtime))
        .collect()
}

fn check_inventory(report: &Report) -> Result<(), String> {
    let digest = |s: &str| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    };
    let entries = report.entries.as_deref().unwrap_or_default();
    if !report.verified
        || !entries
            .first()
            .is_some_and(|e| e.path == "/" && e.kind == "dir")
    {
        return Err("expected a verified inventory from archive --list --verify --json".into());
    }
    if !digest(&report.sha256) || report.used < 96 || report.used > report.size {
        return Err("invalid archive digest or length".into());
    }
    for e in entries {
        if !e.path.starts_with('/')
            || (e.kind == "symlink") != e.target.is_some()
            || (e.kind == "file") != e.sha256.is_some()
            || e.sha256.as_deref().is_some_and(|s| !digest(s))
            || e.xattrs.values().any(|s| !digest(s))
        {
            return Err(format!("invalid inventory entry: {}", e.path));
        }
    }
    Ok(())
}

fn compare_verified(
    mut before: Option<Report>,
    mut after: Option<Report>,
    ignore_mtime: bool,
) -> Result<Comparison, String> {
    let left = before.as_mut().and_then(|r| r.entries.take());
    let right = after.as_mut().and_then(|r| r.entries.take());
    let both = before.as_ref().zip(after.as_ref());
    let byte_identical = both.is_some_and(|(l, r)| l.sha256 == r.sha256);
    for entries in [&left, &right].into_iter().flatten() {
        validate(entries)?;
    }
    let changes = match (left, right) {
        (Some(left), Some(right)) => differences(&left, &right, ignore_mtime),
        _ => Vec::new(),
    };
    if byte_identical && !changes.is_empty() {
        return Err("different inventories for the same archive digest".into());
    }
    Ok(Comparison {
        byte_identical,
        equivalent: both.is_some() && changes.is_empty(),
        before,
        after,
        changes,
    })
}

fn validate(entries: &[Entry]) -> Result<(), String> {
    let mut previous = None;
    for entry in entries {
        let path = entry.path.as_str();
        if matches!(entry.kind, "block" | "char" | "unknown") {
            return Err(format!("cannot compare {} entry {path}", entry.kind));
        }
        if previous == Some(path) {
            return Err(format!("duplicate archive path: {path}"));
        }
        if previous.is_some_and(|p| p > path) {
            return Err(format!("unsorted archive path: {path}"));
        }
        previous = Some(path);
    }
    Ok(())
}

// Sorted paths let us compare hard-link groups by their first name,
// without assuming inode numbers are stable between builds.
fn linked(entries: &[Entry]) -> impl Iterator<Item = (&Entry, &str)> {
    let mut links = HashMap::with_capacity(entries.len());
    entries.iter().map(move |entry| {
        let first = *links.entry(entry.inode).or_insert(entry.path.as_str());
        (entry, first)
    })
}

fn differences(left: &[Entry], right: &[Entry], ignore_mtime: bool) -> Vec<Change> {
    // Both verified inventories are already sorted. Merge them in one
    // pass without allocating a second index of all paths.
    let mut left = linked(left);
    let mut right = linked(right);
    let (mut l, mut r) = (left.next(), right.next());
    let mut changes = Vec::new();
    while l.is_some() || r.is_some() {
        let (entry, fields) = match (l, r) {
            (Some((a, link_a)), Some((b, link_b))) if a.path == b.path => {
                l = left.next();
                r = right.next();
                let fields = [
                    ("kind", a.kind != b.kind),
                    ("mode", a.mode != b.mode),
                    ("uid", a.uid != b.uid),
                    ("gid", a.gid != b.gid),
                    ("mtime", !ignore_mtime && a.mtime != b.mtime),
                    ("target", a.target != b.target),
                    ("hardlink", link_a != link_b),
                    ("content", a.sha256 != b.sha256),
                    ("xattrs", a.xattrs != b.xattrs),
                ]
                .into_iter()
                .filter_map(|(name, changed)| changed.then_some(name))
                .collect();
                (a, fields)
            }
            (Some((a, _)), other) if other.is_none_or(|(b, _)| a.path < b.path) => {
                l = left.next();
                (a, vec!["removed"])
            }
            (_, Some((b, _))) => {
                r = right.next();
                (b, vec!["added"])
            }
            _ => unreachable!(),
        };
        if !fields.is_empty() {
            changes.push(Change {
                path: entry.path.clone(),
                fields,
            });
        }
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, inode: u32) -> Entry {
        Entry {
            path: path.into(),
            kind: "file",
            inode,
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime: 0,
            size: 0,
            target: None,
            sha256: Some("0".repeat(64)),
            xattrs: BTreeMap::new(),
        }
    }

    #[test]
    fn ordered_merge_handles_gaps_and_hardlink_leaders_on_both_sides() {
        let a = [
            file("/a", 1),
            file("/c", 1),
            file("/e", 2),
            file("/g", 3),
            file("/z", 4),
        ];
        let b = [
            file("/b", 2),
            file("/c", 2),
            file("/d", 4),
            file("/g", 5),
            file("/i", 4),
        ];
        let compare = |a: &[Entry], b: &[Entry]| {
            differences(a, b, false)
                .into_iter()
                .map(|c| format!("{} {}", c.path, c.fields.join(",")))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            compare(&a, &b),
            [
                "/a removed",
                "/b added",
                "/c hardlink",
                "/d added",
                "/e removed",
                "/i added",
                "/z removed",
            ]
        );
        assert_eq!(
            compare(&b, &a),
            [
                "/a added",
                "/b removed",
                "/c hardlink",
                "/d removed",
                "/e added",
                "/i removed",
                "/z added",
            ]
        );
        assert!(compare(&a, &a).is_empty());
        assert_eq!(compare(&a, &[]).len(), a.len());
        assert_eq!(compare(&[], &b).len(), b.len());
    }
}
