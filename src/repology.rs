//! `outdated`: compare the recipes' versions with the newest upstream
//! versions Repology knows of.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::recipe::discover;
use crate::util::compare_versions;
use crate::{fetch, info};

const API: &str = "https://repology.org/api/v1/project/";
/// A little over Repology's one request per second.
const RATE_LIMIT: Duration = Duration::from_millis(1100);
const CACHE_FILE: &str = ".repology_cache.json";
const CACHE_MAX_AGE: u64 = 24 * 3600;

/// Recipe categories whose packages Repology names with a prefix.
const CATEGORY_PREFIXES: &[(&str, &str)] = &[
    ("dev-python", "python:"),
    ("dev-perl", "perl:"),
    ("dev-ruby", "ruby:"),
    ("dev-haskell", "haskell:"),
    ("dev-php", "php:"),
];

/// `category/name` → Repology project, where the names differ.
const NAME_OVERRIDES: &[(&str, &str)] = &[];

#[derive(Deserialize)]
struct RepologyPkg {
    version: String,
    status: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Cache {
    entries: BTreeMap<String, CacheEntry>,
    #[serde(skip)]
    changed: BTreeSet<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CacheEntry {
    newest: String,
    timestamp: u64,
}

impl Cache {
    fn load(repo: &Path) -> io::Result<Self> {
        match fs::read(repo.join(CACHE_FILE)) {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Lock only for the merge. Queries can take many minutes and another
    /// process may have refreshed a different set of packages meanwhile.
    fn save(&mut self, repo: &Path) -> io::Result<()> {
        if self.changed.is_empty() {
            return Ok(());
        }
        let dir = fs::File::open(repo)?;
        dir.lock()?;
        let mut latest = Self::load(repo)?;
        for name in &self.changed {
            let entry = &self.entries[name];
            if latest
                .entries
                .get(name)
                .is_none_or(|e| e.timestamp <= entry.timestamp)
            {
                latest.entries.insert(name.clone(), entry.clone());
            }
        }
        crate::recipe::write_atomic(&repo.join(CACHE_FILE), &serde_json::to_vec_pretty(&latest)?)?;
        self.changed.clear();
        Ok(())
    }
}

/// A local version's relationship to the newest upstream version.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Status {
    Outdated,
    Current,
    Ahead,
    NotFound,
    Error,
}

/// One selected recipe, including failed queries and missing projects.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct Comparison {
    pub local: String,
    pub package: String,
    pub status: Status,
    pub upstream: Option<String>,
    /// Explanation for [`Status::Error`]. No version is available on failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `pkg` matches a filter: `category/`, `category/name`, or a bare name.
fn matches_filter(pkg: &str, filters: &[String]) -> bool {
    filters.iter().any(|f| {
        if f.ends_with('/') {
            pkg.starts_with(f.as_str())
        } else if f.contains('/') {
            pkg == f
        } else {
            pkg.split_once('/').is_some_and(|(_, n)| n == f)
        }
    })
}

fn repology_name(pkg: &str) -> String {
    if let Some((_, o)) = NAME_OVERRIDES.iter().find(|(k, _)| *k == pkg) {
        return (*o).to_string();
    }
    let Some((cat, name)) = pkg.split_once('/') else {
        return pkg.to_string();
    };
    match CATEGORY_PREFIXES.iter().find(|(c, _)| *c == cat) {
        Some((_, p)) => format!("{p}{name}"),
        None => name.to_string(),
    }
}

/// The highest version Repology marks `newest` for `project`; empty when
/// there's none.
fn query(project: &str) -> Result<String, String> {
    let Some(body) = fetch::get(&format!("{API}{project}"))? else {
        return Ok(String::new());
    };
    let pkgs: Vec<RepologyPkg> = serde_json::from_slice(&body).map_err(|e| {
        let head = String::from_utf8_lossy(&body[..body.len().min(80)]).into_owned();
        format!("{e} (response starts with {head:?})")
    })?;
    Ok(pkgs
        .into_iter()
        .filter(|p| p.status == "newest")
        .map(|p| p.version)
        .max_by(|a, b| compare_versions(a, b))
        .unwrap_or_default())
}

/// Look up a project by its primary name, keeping even a successful bare
/// fallback under the original name. Never cache a request failure.
fn lookup(
    cache: &mut Cache,
    pkg: &str,
    mut fetch: impl FnMut(&str) -> Result<String, String>,
) -> Result<String, String> {
    let name = repology_name(pkg);
    if let Some(cached) = cache.entries.get(&name) {
        return Ok(cached.newest.clone());
    }
    let mut newest = fetch(&name)?;
    if newest.is_empty()
        && let Some((cat, bare)) = pkg.split_once('/')
        && CATEGORY_PREFIXES.iter().any(|(c, _)| *c == cat)
    {
        newest = fetch(bare)?;
    }
    cache.changed.insert(name.clone());
    cache.entries.insert(
        name,
        CacheEntry {
            newest: newest.clone(),
            timestamp: now(),
        },
    );
    Ok(newest)
}

/// Print an upstream version report. Use [`run_checked`] to detect errors.
pub fn run(repo: &Path, filters: &[String]) {
    if let Err(e) = run_checked(repo, filters) {
        info!("{e}");
    }
}

/// Print an upstream version report and return an error if any query failed.
pub fn run_checked(repo: &Path, filters: &[String]) -> Result<(), String> {
    run_with(repo, filters, Options::default())
}

/// Options for a Repology report.
#[derive(Default)]
#[non_exhaustive]
pub struct Options {
    /// Use fresh cache entries only, never contact Repology.
    pub offline: bool,
    /// Write one JSON array to standard output.
    pub json: bool,
    /// Maximum cache age in seconds. By default, use entries younger than
    /// 24 hours. Zero forces a fresh query and conflicts with offline mode.
    pub max_age: Option<u64>,
}

/// Print a report and return an error if any query failed.
///
/// # Errors
/// A selected recipe is invalid, a filter matches nothing or a query fails.
pub fn run_with(repo: &Path, filters: &[String], options: Options) -> Result<(), String> {
    run_count(repo, filters, options).map(drop)
}

/// Check local recipes before making any queries. Return rows in package
/// order without writing to stdout. Inspect [`Comparison::error`] for failed
/// queries. Use [`Options::offline`] for a read-only report from the cache.
///
/// # Errors
/// A selected recipe or cache option is invalid or a filter matches nothing.
pub fn compare(
    repo: &Path,
    filters: &[String],
    options: &Options,
) -> Result<Vec<Comparison>, String> {
    let max_age = options.max_age.unwrap_or(CACHE_MAX_AGE);
    if options.offline && max_age == 0 {
        return Err("--max-age 0 cannot refresh the cache with --offline".into());
    }
    let mut packages = BTreeMap::new();
    let mut issues = Vec::new();
    for p in discover(repo, filters)? {
        if !filters.is_empty() && !matches_filter(&p.full_name, filters) {
            continue;
        }
        match p.current_version_checked() {
            Ok(Some(version)) => {
                packages.insert(p.full_name, version);
            }
            Ok(None) => {}
            Err(e) => issues.push(format!("{}: {e}", p.full_name)),
        }
    }
    if !issues.is_empty() {
        return Err(issues.join("\n"));
    }
    for f in filters {
        if !packages
            .keys()
            .any(|pkg| matches_filter(pkg, std::slice::from_ref(f)))
        {
            return Err(format!("no packages matched {f:?}"));
        }
    }
    if packages.is_empty() {
        info!("No packages found.");
        return Ok(Vec::new());
    }
    info!(
        "Found {} packages. Checking upstream versions via Repology...",
        packages.len()
    );

    let mut cache = Cache::load(repo).unwrap_or_else(|e| {
        info!("Cannot read {}: {e}", repo.join(CACHE_FILE).display());
        Cache::default()
    });
    // Apply the policy once, so even a forced refresh shares the result
    // between multiple recipes that use the same Repology project.
    let start = now();
    cache
        .entries
        .retain(|_, entry| start.saturating_sub(entry.timestamp) < max_age);
    let save = |cache: &mut Cache| {
        if let Err(e) = cache.save(repo) {
            info!("Cannot update {}: {e}", repo.join(CACHE_FILE).display());
        }
    };

    let mut results = Vec::with_capacity(packages.len());
    let mut fetched = 0usize;
    let mut saved = 0;
    for (pkg, local) in packages {
        let upstream = match lookup(&mut cache, &pkg, |name| {
            if options.offline {
                return Err(format!("no fresh cached result for {name} (--offline)"));
            }
            if fetched > 0 {
                std::thread::sleep(RATE_LIMIT);
            }
            fetched += 1;
            query(name)
        }) {
            Ok(v) => v,
            Err(e) => {
                info!("  [?] {pkg}: error querying repology: {e}");
                results.push(Comparison {
                    package: pkg,
                    local,
                    upstream: None,
                    status: Status::Error,
                    error: Some(e),
                });
                continue;
            }
        };
        if fetched - saved >= 50 {
            save(&mut cache);
            saved = fetched;
        }
        let status = if upstream.is_empty() {
            Status::NotFound
        } else {
            match compare_versions(&local, &upstream) {
                Ordering::Less => Status::Outdated,
                Ordering::Equal => Status::Current,
                Ordering::Greater => Status::Ahead,
            }
        };
        results.push(Comparison {
            package: pkg,
            local,
            upstream: (!upstream.is_empty()).then_some(upstream),
            status,
            error: None,
        });
    }
    if fetched != saved {
        save(&mut cache);
    }

    Ok(results)
}

/// Print a report and return the number of outdated packages.
///
/// # Errors
/// Any error from [`compare`], a failed query or an output failure.
pub fn run_count(repo: &Path, filters: &[String], options: Options) -> Result<usize, String> {
    let results = compare(repo, filters, &options)?;
    let count = |s: Status| results.iter().filter(|r| r.status == s).count();
    let errors = count(Status::Error);
    if options.json {
        crate::util::json_stdout(&results, false)?;
    } else if !results.is_empty() {
        crate::util::stdout(|out| {
            let bar = "=".repeat(70);
            writeln!(out, "\n{bar}")?;
            writeln!(
                out,
                "Results: {} current, {} outdated, {} ahead, {} not found, {} errors",
                count(Status::Current),
                count(Status::Outdated),
                count(Status::Ahead),
                count(Status::NotFound),
                count(Status::Error)
            )?;
            writeln!(out, "{bar}\n")?;
            let outdated: Vec<_> = results
                .iter()
                .filter(|r| r.status == Status::Outdated)
                .collect();
            if outdated.is_empty() {
                if errors + count(Status::NotFound) == 0 {
                    writeln!(out, "All packages are up to date!")?;
                } else {
                    writeln!(
                        out,
                        "No newer versions found. Some upstream versions are unknown."
                    )?;
                }
            } else {
                writeln!(out, "Outdated packages ({}):\n", outdated.len())?;
                let wp = outdated.iter().map(|r| r.package.len()).max().unwrap_or(0);
                let wl = outdated.iter().map(|r| r.local.len()).max().unwrap_or(0);
                for row in outdated {
                    writeln!(
                        out,
                        "  {:<wp$}  {:>wl$}  ->  {}",
                        row.package,
                        row.local,
                        row.upstream.as_deref().unwrap_or_default()
                    )?;
                }
                writeln!(out)?;
            }
            Ok(())
        })?;
    }
    if errors > 0 {
        return Err(format!("Repology check incomplete ({errors} errors)"));
    }
    Ok(count(Status::Outdated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_reports_preserve_each_others_cache_updates() {
        let repo = std::env::temp_dir().join(format!("apkg-repology-{}", std::process::id()));
        fs::create_dir(&repo).unwrap();
        let mut older = Cache::load(&repo).unwrap();
        let mut newer = Cache::load(&repo).unwrap();
        lookup(&mut older, "demo/a", |_| Ok("1".into())).unwrap();
        lookup(&mut older, "demo/b", |_| Ok("1".into())).unwrap();
        older.entries.get_mut("a").unwrap().timestamp = 1;
        lookup(&mut newer, "demo/a", |_| Ok("2".into())).unwrap();
        lookup(&mut newer, "demo/c", |_| Ok("3".into())).unwrap();
        newer.save(&repo).unwrap();
        older.save(&repo).unwrap();
        let merged = Cache::load(&repo).unwrap();
        assert_eq!(merged.entries["a"].newest, "2");
        assert_eq!(merged.entries["b"].newest, "1");
        assert_eq!(merged.entries["c"].newest, "3");
        assert!(older.changed.is_empty());
        let path = repo.join(CACHE_FILE);
        fs::write(&path, "invalid cache").unwrap();
        lookup(&mut older, "demo/d", |_| Ok("4".into())).unwrap();
        assert!(older.save(&repo).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "invalid cache");
        assert!(older.changed.contains("d"));
        fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn fallback_results_are_cached_but_errors_are_retried() {
        let mut cache = Cache::default();
        let pkg = "dev-python/requests";
        let err = lookup(&mut cache, pkg, |name| match name {
            "python:requests" => Ok(String::new()),
            "requests" => Err("failed to connect".into()),
            _ => unreachable!(),
        });
        assert!(err.is_err());
        assert!(cache.entries.is_empty());
        let value = lookup(&mut cache, pkg, |name| match name {
            "python:requests" => Ok(String::new()),
            "requests" => Ok("42".to_string()),
            _ => unreachable!(),
        })
        .unwrap();
        assert_eq!(value, "42");
        assert_eq!(
            lookup(&mut cache, pkg, |_| panic!("expected cache hit")).unwrap(),
            "42"
        );
    }

    #[test]
    fn names_and_filters() {
        assert_eq!(repology_name("dev-python/requests"), "python:requests");
        assert_eq!(repology_name("sys-libs/zlib"), "zlib");
        let f = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert!(matches_filter("sys-libs/zlib", &f(&["sys-libs/"])));
        assert!(matches_filter("sys-libs/zlib", &f(&["zlib"])));
        assert!(!matches_filter("sys-libs/zlib", &f(&["dev-libs/"])));
    }
}
