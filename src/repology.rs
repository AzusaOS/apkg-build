//! `outdated`: compare the recipes' versions with the newest upstream
//! versions Repology knows of.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::recipe::all_packages;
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
    entries: HashMap<String, CacheEntry>,
}

#[derive(Serialize, Deserialize)]
struct CacheEntry {
    newest: String,
    timestamp: u64,
}

#[derive(PartialEq, Eq)]
enum Status {
    Outdated,
    Current,
    Ahead,
    NotFound,
    Error,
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

pub fn run(repo: &Path, filters: &[String]) {
    let packages: BTreeMap<String, String> = all_packages(repo)
        .into_iter()
        .filter(|p| filters.is_empty() || matches_filter(&p.full_name, filters))
        .filter_map(|p| Some((p.full_name.clone(), p.current_version()?)))
        .collect();
    if packages.is_empty() {
        info!("No packages found.");
        return;
    }
    info!(
        "Found {} packages. Checking upstream versions via Repology...",
        packages.len()
    );

    let cache_path = repo.join(CACHE_FILE);
    let mut cache: Cache = fs::read(&cache_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let save = |cache: &Cache| {
        if let Ok(s) = serde_json::to_string_pretty(cache) {
            let _ = fs::write(&cache_path, s);
        }
    };

    let mut results: Vec<(String, String, String, Status)> = Vec::new();
    let mut fetched = 0usize;
    for (pkg, local) in &packages {
        let mut name = repology_name(pkg);
        let cached = cache
            .entries
            .get(&name)
            .filter(|e| now().saturating_sub(e.timestamp) < CACHE_MAX_AGE)
            .map(|e| e.newest.clone());
        let upstream = match cached {
            Some(v) => v,
            None => {
                if fetched > 0 {
                    std::thread::sleep(RATE_LIMIT);
                }
                fetched += 1;
                let mut v = match query(&name) {
                    Ok(v) => v,
                    Err(e) => {
                        info!("  [?] {pkg}: error querying repology: {e}");
                        results.push((pkg.clone(), local.clone(), String::new(), Status::Error));
                        continue;
                    }
                };
                // not found under the prefixed name: try the bare one
                let (cat, bare) = pkg.split_once('/').unwrap_or(("", pkg));
                if v.is_empty() && CATEGORY_PREFIXES.iter().any(|(c, _)| *c == cat) {
                    std::thread::sleep(RATE_LIMIT);
                    fetched += 1;
                    if let Ok(b) = query(bare)
                        && !b.is_empty()
                    {
                        name = bare.to_string();
                        v = b;
                    }
                }
                cache.entries.insert(
                    name,
                    CacheEntry {
                        newest: v.clone(),
                        timestamp: now(),
                    },
                );
                if fetched.is_multiple_of(50) {
                    save(&cache);
                }
                v
            }
        };
        let status = if upstream.is_empty() {
            Status::NotFound
        } else {
            match compare_versions(local, &upstream) {
                Ordering::Less => Status::Outdated,
                Ordering::Equal => Status::Current,
                Ordering::Greater => Status::Ahead,
            }
        };
        results.push((pkg.clone(), local.clone(), upstream, status));
    }
    save(&cache);

    let count = |s: Status| results.iter().filter(|r| r.3 == s).count();
    let bar = "=".repeat(70);
    println!("\n{bar}");
    println!(
        "Results: {} current, {} outdated, {} ahead, {} not found, {} errors",
        count(Status::Current),
        count(Status::Outdated),
        count(Status::Ahead),
        count(Status::NotFound),
        count(Status::Error)
    );
    println!("{bar}\n");
    let outdated: Vec<_> = results.iter().filter(|r| r.3 == Status::Outdated).collect();
    if outdated.is_empty() {
        println!("All packages are up to date!");
        return;
    }
    println!("Outdated packages ({}):\n", outdated.len());
    let wp = outdated.iter().map(|r| r.0.len()).max().unwrap_or(0);
    let wl = outdated.iter().map(|r| r.1.len()).max().unwrap_or(0);
    for (pkg, local, up, _) in outdated {
        println!("  {pkg:<wp$}  {local:>wl$}  ->  {up}");
    }
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;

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
