//! The recipes repository (azusa-opensource-recipes): where it is, cloning
//! and updating it.

use std::path::PathBuf;
use std::process::Command;

use crate::info;

const REPO_URL: &str = "https://github.com/AzusaOS/azusa-opensource-recipes.git";

/// The recipes checkout: `$APKG_RECIPES`, `~/apkg-recipes`,
/// `~/projects/apkg-recipes`, else `~/.cache/apkg-recipes` (`/tmp` without a
/// home).
pub fn path() -> PathBuf {
    if let Some(p) = std::env::var_os("APKG_RECIPES") {
        return PathBuf::from(p);
    }
    let home = std::env::home_dir();
    if let Some(home) = &home {
        for sub in ["apkg-recipes", "projects/apkg-recipes"] {
            let p = home.join(sub);
            if p.exists() {
                return p;
            }
        }
    }
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".cache")))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("apkg-recipes")
}

/// Clone the repository if there is no checkout yet.
pub fn ensure() -> Result<PathBuf, String> {
    ensure_with_offline(false)
}

/// Locate the recipes checkout. In offline mode never attempt a clone.
pub fn ensure_with_offline(offline: bool) -> Result<PathBuf, String> {
    let p = path();
    if p.is_dir() {
        return Ok(p);
    }
    if offline {
        return Err(format!(
            "no local recipes directory at {} (offline). Set APKG_RECIPES or run apkg-build update first",
            p.display()
        ));
    }
    info!("Repository not found, checking out to {}...", p.display());
    let st = Command::new("git")
        .args(["clone", REPO_URL])
        .arg(&p)
        .status()
        .map_err(|e| format!("git clone: {e}"))?;
    if !st.success() {
        return Err(format!("git clone failed: {st}"));
    }
    Ok(p)
}

/// `git pull` the checkout.
pub fn update() -> Result<(), String> {
    let p = ensure()?;
    info!("Updating repository {}...", p.display());
    let st = Command::new("git")
        .arg("pull")
        .current_dir(&p)
        .status()
        .map_err(|e| format!("git pull: {e}"))?;
    if st.success() {
        Ok(())
    } else {
        Err(format!("git pull failed: {st}"))
    }
}
