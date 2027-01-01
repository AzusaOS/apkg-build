//! Prefetch or verify static declarative downloads without a guest.
use std::path::{Path, PathBuf};

use crate::build::{Definition, Inputs, Settings, apply_env};
use crate::recipe::{FileInfo, Metadata, Package};
use crate::sources::{self, Cache};

/// One verified download. The path is in the builder cache or the explicitly
/// supplied distfiles directory.
#[derive(Debug, serde::Serialize)]
#[non_exhaustive]
pub struct Distfile {
    pub name: String,
    pub path: PathBuf,
    #[serde(flatten)]
    pub info: FileInfo,
}

/// Obtain the selected version's static downloads without executing any
/// recipe code. An ordinary online fetch records hashes after the full set
/// succeeds. Offline and strict checks leave the checkout unchanged.
///
/// # Errors
/// Invalid selection, shell-generated or Git sources, or any download or
/// verification error. This operation never publishes sources.
pub fn fetch_sources(
    repo: &Path,
    name: &str,
    settings: &Settings,
) -> Result<Vec<Distfile>, String> {
    if settings.prefer_script || settings.upload_sources {
        return Err("fetch requires a declarative recipe without source uploads".into());
    }
    settings.target()?;
    let pkg = Package::find(repo, name)?;
    if !pkg.has_config() {
        return Err(format!(
            "{}: fetch requires a build.toml or build.yaml recipe",
            pkg.full_name
        ));
    }
    let def = Inputs::read(&pkg)?.resolve(&pkg, settings, true)?;
    obtain(&pkg, settings, &def)
}

pub(crate) fn obtain(
    pkg: &Package,
    settings: &Settings,
    def: &Definition,
) -> Result<Vec<Distfile>, String> {
    if !def.i.source_script.is_empty() {
        return Err("source_script needs a guest, cannot determine every download locally".into());
    }
    if def.sources.iter().any(|(_, file)| file.is_none()) {
        return Err("Git checkouts require a build, cannot prefetch them as distfiles".into());
    }
    let cache = Cache {
        pkg,
        settings,
        refresh: false,
    };
    let mut updates = Metadata::default();
    let mut files = Vec::with_capacity(def.sources.len());
    let mut errors = Vec::new();
    let mut vars = def.vars.clone();
    apply_env(&mut vars, &def.i.env);
    for (source, _) in &def.sources {
        match cache.get(source, &vars["PV"], &def.meta, &mut updates) {
            Ok((name, path)) => files.push(Distfile {
                info: updates.files[&name].clone(),
                name,
                path,
            }),
            Err(e) if settings.offline => errors.push(e),
            Err(e) => return Err(e),
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    if !settings.offline && !settings.strict {
        sources::commit(pkg, &def.meta, updates)?;
    }
    Ok(files)
}
