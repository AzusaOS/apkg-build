//! Converters to `build.toml`:
//!
//! * [`convert_package`]: from `{name}-{version}.sh` scripts. Scripts of
//!   the usual shape (`get`, `apatch`, `importpkg`, one of `doconf`,
//!   `docmake`, `domeson`, `perlsetup`, `python_do_standard_package`, plain
//!   `make`, then `finalize`) become engine settings and hooks; any other
//!   is kept whole as a `script` hook. Review the result; the scripts stay
//!   buildable as they are.
//! * [`migrate_package`]: from the former `build.yaml` / `metadata.yaml`,
//!   losslessly.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::{fs, io};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::info;
use crate::recipe::{
    BUILD_TOML, BUILD_YAML, BuildConfig, FileInfo, Instructions, METADATA_TOML, METADATA_YAML,
    Metadata, Package, PendingWrite, Script, Versions, discover, strip_revision, write_atomic,
};
use crate::shconv::{self, Kind};

/// The `build.toml` for a package's scripts: one `[[build]]` entry for
/// the newest, matching every version (`*`), and one per older version
/// whose script converts differently. Versions are listed without their
/// `-rN` revision. The second value tells whether every script converted
/// declaratively (see [`crate::shconv`]).
fn config_from_scripts(scripts: &[(String, String)]) -> (BuildConfig, bool) {
    let mut by_version: Vec<(String, Instructions, Kind)> = Vec::new();
    for (version, text) in scripts {
        let v = strip_revision(version).to_string();
        let (i, kind) = shconv::convert(text);
        // the latest revision of a version wins (scripts come oldest first)
        by_version.retain(|(x, _, _)| *x != v);
        by_version.push((v, i, kind));
    }
    let all_declarative = by_version.iter().all(|(_, _, k)| *k == Kind::Declarative);
    let mut build: Vec<Instructions> = Vec::new();
    if let Some((_, latest, _)) = by_version.last() {
        for (v, i, _) in &by_version[..by_version.len() - 1] {
            if i != latest {
                build.push(Instructions {
                    version: v.clone(),
                    ..i.clone()
                });
            }
        }
        build.push(latest.clone());
    }
    let list: Vec<String> = by_version.into_iter().map(|(v, _, _)| v).collect();
    (
        BuildConfig {
            versions: Some(Versions {
                stable: list.last().cloned().unwrap_or_default(),
                list,
            }),
            build,
        },
        all_declarative,
    )
}

/// Controls how [`convert_package_with`] and [`migrate_package_with`] write files.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Options {
    /// Print the proposed TOML to stdout without changing the recipes.
    pub dry_run: bool,
    /// Replace existing TOML files. Bulk script conversion still skips
    /// packages that already have a build recipe.
    pub force: bool,
    /// Write review copies to `<out_dir>/<category>/<name>/`. Never
    /// replace files in the source package or delete the YAML originals.
    pub out_dir: Option<PathBuf>,
}

impl Options {
    /// Hold the source lock during an in-place update. A copy only needs
    /// that lock while reading. Switch to locking its destination, avoiding
    /// a second simultaneous lock if two copies go in opposite directions.
    fn output(
        &self,
        pkg: &Package,
        source_lock: fs::File,
    ) -> Result<(PathBuf, Option<fs::File>), String> {
        let Some(root) = &self.out_dir else {
            return Ok((pkg.dir.clone(), Some(source_lock)));
        };
        drop(source_lock);
        let name = &pkg.full_name;
        if name.split('/').count() != 2 || name.split('/').any(|p| matches!(p, "" | "." | "..")) {
            return Err(format!(
                "expected category/package for review output, got {name}"
            ));
        }
        let dir = root.join(name);
        if !self.dry_run {
            fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        } else if !dir
            .try_exists()
            .map_err(|e| format!("{}: {e}", dir.display()))?
        {
            return Ok((dir, None));
        }
        let dest = dir
            .canonicalize()
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        if dest == pkg.dir.canonicalize().map_err(|e| e.to_string())? {
            return Err(format!(
                "--out-dir would overwrite the source package {name}"
            ));
        }
        if self.dry_run {
            return Ok((dir, None));
        }
        let output = Package {
            dir,
            full_name: name.clone(),
        };
        let lock = output
            .lock()
            .map_err(|e| format!("{}: {e}", output.dir.display()))?;
        Ok((output.dir, Some(lock)))
    }
}

fn checked_toml<T: Serialize + DeserializeOwned + PartialEq>(value: &T) -> Result<String, String> {
    let text = toml::to_string_pretty(value).map_err(|e| e.to_string())?;
    let back: T = toml::from_str(&text).map_err(|e| format!("round trip: {e}"))?;
    if &back != value {
        return Err("round trip through TOML changed the data".into());
    }
    Ok(text)
}

/// Check both destinations before staging any writes. A dry run previews
/// conflicts too, so it can be used to review an intended replacement.
fn check_output(path: &Path, text: &str, options: &Options) -> Result<(), String> {
    let exists = match fs::symlink_metadata(path) {
        Ok(m) if !m.is_file() => return Err(format!("{} is not a regular file", path.display())),
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if options.dry_run {
        crate::util::stdout(|out| writeln!(out, "# {}\n{text}", path.display()))?;
        if !exists {
            info!("Would create {}", path.display());
        } else if options.force {
            info!("Would replace {} (--force)", path.display());
        } else {
            info!(
                "Conflict: {} already exists (use --force to replace it)",
                path.display()
            );
        }
    } else if exists && !options.force {
        return Err(format!(
            "{} already exists (use --force to replace it)",
            path.display()
        ));
    }
    Ok(())
}

/// Show which scripts would be ignored, including non-recipe helpers
/// and older revisions of the same version. An empty selection skips all.
fn ignored_scripts(pkg: &Package, scripts: &[Script]) -> Vec<String> {
    let chosen: BTreeMap<_, _> = scripts
        .iter()
        .map(|s| (strip_revision(&s.version), &s.path))
        .collect();
    let mut ignored = fs::read_dir(&pkg.dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|x| x == "sh"))
        .collect::<BTreeSet<_>>();
    for path in chosen.values() {
        ignored.remove(*path);
    }
    ignored
        .into_iter()
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect()
}

fn preview_scripts(pkg: &Package, scripts: &[Script]) {
    let ignored = ignored_scripts(pkg, scripts);
    if !ignored.is_empty() {
        info!("{}: ignored scripts: {}", pkg.full_name, ignored.join(", "));
    }
}

fn preview_conversion(pkg: &Package, scripts: &[Script]) {
    preview_scripts(pkg, scripts);
    for name in [METADATA_YAML, METADATA_TOML] {
        let path = pkg.dir.join(name);
        if path.exists() {
            info!(
                "Ignored {} (script conversion leaves metadata unchanged)",
                path.display()
            );
        }
    }
}

/// Write `build.toml` for a package from its shell scripts.
pub fn convert_package(pkg: &Package) -> Result<(), String> {
    convert_package_with(pkg, Options::default())
}

/// Convert a package, or preview the generated TOML when `options.dry_run`.
pub fn convert_package_with(pkg: &Package, options: Options) -> Result<(), String> {
    convert_scripts(pkg, &options).map(|_| ())
}

/// [`convert_package_with`], telling whether it was all declarative.
fn convert_scripts(pkg: &Package, options: &Options) -> Result<bool, String> {
    let source_lock = pkg.lock().map_err(|e| e.to_string())?;
    if pkg.has_yaml() && !options.dry_run && options.out_dir.is_none() {
        return Err(format!(
            "{} uses {BUILD_YAML}, migrate it first to preserve its metadata",
            pkg.full_name
        ));
    }
    let scripts = pkg.scripts();
    if options.dry_run {
        preview_conversion(pkg, &scripts);
    }
    if scripts.is_empty() {
        return Err("no shell scripts found".into());
    }
    let mut texts = Vec::with_capacity(scripts.len());
    for script in scripts {
        let text = fs::read_to_string(&script.path)
            .map_err(|e| format!("{}: {e}", script.path.display()))?;
        texts.push((script.version, text));
    }
    let (cfg, declarative) = config_from_scripts(&texts);
    let text = checked_toml(&cfg)?;
    let (dir, _lock) = options.output(pkg, source_lock)?;
    let path = dir.join(BUILD_TOML);
    check_output(&path, &text, options)?;
    if !options.dry_run {
        write_atomic(&path, text.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
    } else if pkg.has_yaml() && options.out_dir.is_none() {
        info!(
            "Conflict: {} uses {BUILD_YAML}, migrate it first to preserve metadata",
            pkg.full_name
        );
    }
    info!(
        "{} {}{}",
        if options.dry_run {
            "Previewed"
        } else {
            "Created"
        },
        path.display(),
        if declarative {
            ""
        } else {
            " (some scripts kept as a `script` hook)"
        }
    );
    Ok(declarative)
}

/// Convert every package with scripts and no YAML or TOML recipe. A
/// `limit` of 0 means all.
pub fn convert_all(repo: &Path, limit: usize) {
    convert_batch(repo, limit, Options::default());
}

/// Convert all script-only packages and return (done, failed).
pub fn convert_all_with(repo: &Path, options: Options) -> (usize, usize) {
    convert_batch(repo, 0, options)
}

fn convert_batch(repo: &Path, limit: usize, mut options: Options) -> (usize, usize) {
    // A bulk operation never overwrites an existing build recipe.
    if options.out_dir.is_none() {
        options.force = false;
    }
    let (mut converted, mut declarative, mut failed) = (0, 0, 0);
    let packages = match discover(repo, &[]) {
        Ok(packages) => packages,
        Err(e) => {
            info!("Reading packages: {e}");
            return (0, 1);
        }
    };
    for pkg in packages {
        if pkg.has_config() || pkg.scripts().is_empty() {
            if options.dry_run {
                if pkg.has_config() {
                    let file = if pkg.has_toml() {
                        BUILD_TOML
                    } else {
                        BUILD_YAML
                    };
                    info!("Skipped {} (existing recipe {file})", pkg.full_name);
                } else {
                    info!("Skipped {} (no matching scripts)", pkg.full_name);
                }
                preview_conversion(&pkg, &[]);
            }
            continue;
        }
        match convert_scripts(&pkg, &options) {
            Ok(d) => {
                converted += 1;
                declarative += usize::from(d);
            }
            Err(e) => {
                info!("{}: {e}", pkg.full_name);
                failed += 1;
            }
        }
        if limit > 0 && converted >= limit {
            break;
        }
    }
    info!(
        "{} {converted} packages, {declarative} declaratively, {} with scripts kept as hooks, {failed} failed",
        if options.dry_run {
            "Previewed"
        } else {
            "Converted"
        },
        converted - declarative
    );
    (converted, failed)
}

// ---- build.yaml → build.toml ---------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct YamlConfig {
    versions: Option<Versions>,
    #[serde(default)]
    build: Vec<YamlInstruction>,
    #[serde(default)]
    files: BTreeMap<String, YamlFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct YamlMeta {
    #[serde(default)]
    files: BTreeMap<String, YamlFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct YamlFile {
    size: u64,
    added: Option<String>,
    #[serde(default)]
    hashes: BTreeMap<String, String>,
}

impl From<YamlFile> for FileInfo {
    fn from(f: YamlFile) -> Self {
        Self {
            size: f.size,
            // Go's zero time means "unknown"
            added: f.added.filter(|a| !a.starts_with("0001-01-01")),
            hashes: f.hashes,
        }
    }
}

/// Keep the original spelling of each version by asking serde_yaml for
/// a String directly. A generic Value would round `1.10` to `1.1` before
/// deserialization into Instructions. Versions and Metadata use typed
/// fields for the same reason.
#[derive(Debug)]
struct YamlInstruction(Instructions);

impl<'de> Deserialize<'de> for YamlInstruction {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{Error, MapAccess, Visitor};
        use serde_yaml::Value;

        struct Entry;
        impl<'de> Visitor<'de> for Entry {
            type Value = YamlInstruction;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a build instruction")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = serde_yaml::Mapping::new();
                while let Some(name) = map.next_key::<String>()? {
                    let key = match name.as_str() {
                        "importpkg" => "import",
                        "pre_compile" => "compile_pre",
                        "makevars" => "arguments",
                        name => name,
                    };
                    let value = match key {
                        "version" | "engine" => Value::String(map.next_value()?),
                        "archive_load" => Value::Bool(map.next_value()?),
                        _ => yaml_words(&name, map.next_value()?).map_err(M::Error::custom)?,
                    };
                    if fields.insert(Value::String(key.into()), value).is_some() {
                        return Err(M::Error::custom(format!("duplicate field {key}")));
                    }
                }
                let mut i: Instructions =
                    serde_yaml::from_value(Value::Mapping(fields)).map_err(M::Error::custom)?;
                if i.engine == "make" {
                    // The make engine already runs in the source directory.
                    i.options.retain(|o| o != "inplace");
                }
                Ok(YamlInstruction(i))
            }
        }
        d.deserialize_map(Entry)
    }
}

/// Old recipes may give a single word where the current schema expects a list.
fn yaml_words(name: &str, value: serde_yaml::Value) -> Result<serde_yaml::Value, String> {
    use serde_yaml::Value;
    let mut words = match value {
        Value::Sequence(words) => words,
        scalar => vec![scalar],
    };
    for word in &mut words {
        if let Value::Number(n) = word {
            if n.is_f64() {
                return Err(format!(
                    "quote the number in {name} to preserve its spelling"
                ));
            }
            *word = Value::String(n.to_string());
        }
        // Legacy makevars used shell quoting, e.g. DESTDIR="${D}".
        if name == "makevars"
            && let Value::String(arg) = word
            && let Some((k, v)) = arg.split_once('=')
            && let Some(v) = v.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
        {
            *arg = format!("{k}={v}");
        }
    }
    Ok(Value::Sequence(words))
}

/// A package's `build.yaml` recipe and its downloaded files (its `files`,
/// and `metadata.yaml`'s, which win), as `build.toml` would hold them.
pub(crate) fn read_yaml(pkg: &Package) -> Result<(BuildConfig, Metadata), String> {
    read_yaml_with_preview(pkg, false)
}

fn read_yaml_with_preview(pkg: &Package, preview: bool) -> Result<(BuildConfig, Metadata), String> {
    let by = pkg.dir.join(BUILD_YAML);
    let my = pkg.dir.join(METADATA_YAML);
    let text = fs::read_to_string(&by).map_err(|e| format!("{}: {e}", by.display()))?;
    let y: YamlConfig =
        serde_yaml::from_str(&text).map_err(|e| format!("{}: {e}", by.display()))?;
    let mut meta = Metadata {
        files: y.files.into_iter().map(|(k, v)| (k, v.into())).collect(),
    };
    if my.exists() {
        let t = fs::read_to_string(&my).map_err(|e| format!("{}: {e}", my.display()))?;
        let m: YamlMeta = serde_yaml::from_str(&t).map_err(|e| format!("{}: {e}", my.display()))?;
        // metadata.yaml wins: it's what the build kept up to date
        for (name, file) in m.files {
            if preview && meta.files.contains_key(&name) {
                info!(
                    "{}: {METADATA_YAML} overrides {BUILD_YAML} metadata for {name}",
                    pkg.full_name
                );
            }
            meta.files.insert(name, file.into());
        }
    }
    let cfg = BuildConfig {
        versions: y.versions,
        build: y.build.into_iter().map(|i| i.0).collect(),
    };
    Ok((cfg, meta))
}

/// `meta` as `metadata.yaml`, in the Go tool's layout (four-space indents).
pub(crate) fn yaml_metadata(meta: &Metadata) -> Result<String, String> {
    let text = serde_yaml::to_string(meta).map_err(|e| e.to_string())?;
    Ok(text
        .lines()
        .map(|l| {
            let indent = l.len() - l.trim_start_matches(' ').len();
            format!("{}{}\n", " ".repeat(indent * 2), &l[indent..])
        })
        .collect())
}

/// Differences in file records compared with the destination TOML. A
/// replacement could drop records even if all YAML entries are preserved.
fn metadata_changes(old: &Metadata, new: &Metadata) -> Vec<String> {
    let mut changes = Vec::new();
    for (name, file) in &new.files {
        match old.files.get(name) {
            Some(current) if current == file => {}
            Some(_) => changes.push(format!("update {name}")),
            None => changes.push(format!("add {name}")),
        }
    }
    for name in old.files.keys() {
        if !new.files.contains_key(name) {
            changes.push(format!("remove {name}"));
        }
    }
    changes
}

fn preview_metadata(path: &Path, proposed: &Metadata) {
    let old = match fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|e| e.to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Metadata::default()),
        Err(e) => Err(e.to_string()),
    };
    match old {
        Ok(old) => {
            let changes = metadata_changes(&old, proposed);
            if changes.is_empty() {
                info!("{}: metadata records unchanged", path.display());
            } else {
                info!("{}: would {}", path.display(), changes.join(", "));
            }
        }
        Err(e) => info!(
            "Cannot compare existing metadata in {}: {e}",
            path.display()
        ),
    }
}

/// Replace a package's `build.yaml` (and `metadata.yaml`) with `build.toml`
/// and `metadata.toml`.
pub fn migrate_package(pkg: &Package) -> Result<(), String> {
    migrate_package_with(pkg, Options::default())
}

/// Migrate one recipe and its metadata, or preview both proposed files.
pub fn migrate_package_with(pkg: &Package, options: Options) -> Result<(), String> {
    let source_lock = pkg.lock().map_err(|e| e.to_string())?;
    let by = pkg.dir.join(BUILD_YAML);
    let my = pkg.dir.join(METADATA_YAML);
    let (cfg, meta) = read_yaml_with_preview(pkg, options.dry_run)?;
    let recipe = checked_toml(&cfg)?;
    let metadata = (!meta.files.is_empty() || my.exists())
        .then(|| checked_toml(&meta))
        .transpose()?;
    let (dir, _lock) = options.output(pkg, source_lock)?;
    let bt = dir.join(BUILD_TOML);
    let mt = dir.join(METADATA_TOML);
    check_output(&bt, &recipe, &options)?;
    if let Some(text) = &metadata {
        check_output(&mt, text, &options)?;
    }
    if options.dry_run {
        preview_scripts(pkg, &[]);
        if metadata.is_some() {
            preview_metadata(&mt, &meta);
        } else if mt.exists() {
            info!("Would keep {} unchanged", mt.display());
        }
        if options.out_dir.is_none() {
            for path in [&by, &my] {
                if path.exists() {
                    info!("Would remove {} after successful migration", path.display());
                }
            }
        } else {
            info!("Would keep YAML originals in {}", pkg.dir.display());
        }
    } else {
        publish(&bt, &recipe, &mt, metadata.as_deref())
            .map_err(|e| format!("writing {}: {e}", pkg.full_name))?;
        if options.out_dir.is_none() {
            if my.exists() {
                fs::remove_file(&my).map_err(|e| format!("{}: {e}", my.display()))?;
            }
            fs::remove_file(&by).map_err(|e| format!("{}: {e}", by.display()))?;
        }
    }
    info!(
        "{} {}: {BUILD_TOML}{}",
        if options.dry_run {
            "Previewed"
        } else if options.out_dir.is_some() {
            "Created review copy in"
        } else {
            "Migrated"
        },
        dir.display(),
        if metadata.is_some() {
            ", metadata.toml"
        } else {
            ""
        }
    );
    Ok(())
}

/// Stage both files, publishing the recipe last so the YAML remains active
/// until the metadata is ready. Restore the previous metadata if that fails.
fn publish(build: &Path, recipe: &str, meta: &Path, metadata: Option<&str>) -> io::Result<()> {
    let recipe = PendingWrite::new(build, recipe.as_bytes())?;
    let Some(text) = metadata else {
        return recipe.commit();
    };
    let previous = match fs::read(meta) {
        Ok(data) => Some(PendingWrite::new(meta, &data)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    PendingWrite::new(meta, text.as_bytes())?.commit()?;
    if let Err(e) = recipe.commit() {
        match previous {
            Some(old) => old.commit(),
            None => fs::remove_file(meta),
        }
        .map_err(|restore| {
            io::Error::other(format!("{e}, restoring {}: {restore}", meta.display()))
        })?;
        return Err(e);
    }
    Ok(())
}

/// Migrate every package that has a `build.yaml`; returns (done, failed).
pub fn migrate_all(repo: &Path) -> (usize, usize) {
    migrate_all_with(repo, Options::default())
}

/// Migrate (or preview) all YAML recipes and return (done, failed).
pub fn migrate_all_with(repo: &Path, options: Options) -> (usize, usize) {
    let (mut ok, mut failed) = (0, 0);
    let packages = match discover(repo, &[]) {
        Ok(packages) => packages,
        Err(e) => {
            info!("Reading packages: {e}");
            return (0, 1);
        }
    };
    for pkg in packages {
        if !pkg.dir.join(BUILD_YAML).exists() {
            if options.dry_run && pkg.dir.join(METADATA_YAML).exists() {
                info!(
                    "Ignored {} (no {BUILD_YAML})",
                    pkg.dir.join(METADATA_YAML).display()
                );
            }
            continue;
        }
        match migrate_package_with(&pkg, options.clone()) {
            Ok(()) => ok += 1,
            Err(e) => {
                info!("{}: {e}", pkg.full_name);
                failed += 1;
            }
        }
    }
    (ok, failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_to_a_config() {
        let new = "get https://x/${P}.tar.gz\ncd \"${T}\"\nCMAKE_ROOT=\"${S}/build/cmake\" docmake -DFOO=1\nfinalize\n";
        let old = "get https://x/${P}.tar.gz\ncd \"${T}\"\ndocmake\nfinalize\n";
        let (cfg, declarative) = config_from_scripts(&[
            ("1.0".into(), old.into()),
            ("1.1".into(), new.into()),
            ("1.2-r1".into(), new.into()),
        ]);
        assert!(declarative);
        let v = cfg.versions.unwrap();
        assert_eq!(v.list, ["1.0", "1.1", "1.2"]);
        assert_eq!(v.stable, "1.2");
        assert_eq!(cfg.build.len(), 2);
        assert_eq!(cfg.build[0].version, "1.0");
        assert!(cfg.build[0].arguments.is_empty());
        assert_eq!(cfg.build[1].version, "*");
        assert_eq!(cfg.build[1].env, ["CMAKE_ROOT=${S}/build/cmake"]);
        assert_eq!(cfg.build[1].arguments, ["-DFOO=1"]);

        let (cfg, declarative) = config_from_scripts(&[(
            "2".into(),
            "get https://x/a.tgz\nfoo | bar\nfinalize\n".into(),
        )]);
        assert!(!declarative);
        assert_eq!(cfg.build[0].engine, "none");
        assert_eq!(cfg.build[0].script, ["cd \"${WORKDIR}\"\nfoo | bar\n"]);
    }

    #[test]
    fn yaml_numbers_stay_exact() {
        let y: YamlConfig = serde_yaml::from_str(
            r#"
versions:
  list: [3.3, 1.1, 1.10, "1.20", 1.00, 1e2]
  stable: 1.10
build:
  - version: 1.10
    source: https://x/y.tgz
"#,
        )
        .unwrap();
        let versions = y.versions.unwrap();
        assert_eq!(versions.list, ["3.3", "1.1", "1.10", "1.20", "1.00", "1e2"]);
        assert_eq!(versions.stable, "1.10");
        assert_eq!(y.build[0].0.version, "1.10");
        assert_eq!(y.build[0].0.source, ["https://x/y.tgz"]);
    }

    #[test]
    fn legacy_make_recipe_and_conflicting_aliases() {
        let input = r#"
versions:
  stable: 1.1.1l
build:
  - version: "*"
    source: https://www.openssl.org/source/${P}.tar.gz
    engine: make
    options: [inplace]
    importpkg: [zlib]
    pre_compile: ./config shared
    makevars:
      - MANSUFFIX=ssl
      - DESTDIR="${D}"
"#;
        let y: YamlConfig = serde_yaml::from_str(input).unwrap();
        assert_eq!(y.versions.unwrap().latest(), Some("1.1.1l"));
        let i = &y.build[0].0;
        assert_eq!(i.arguments, ["MANSUFFIX=ssl", "DESTDIR=${D}"]);
        assert_eq!(i.compile_pre, ["./config shared"]);
        assert_eq!(i.import, ["zlib"]);
        assert!(i.options.is_empty());
        assert!(serde_yaml::from_str::<YamlConfig>(&format!("{input}    import: [foo]")).is_err());
    }

    fn fixture(id: &str) -> (std::path::PathBuf, Package) {
        let root = std::env::temp_dir().join(format!("apkg-convert-{id}-{}", std::process::id()));
        fs::create_dir_all(root.join("cat/x")).unwrap();
        let pkg = Package::find(&root, "cat/x").unwrap();
        (root, pkg)
    }

    const PREVIEW: Options = Options {
        out_dir: None,
        dry_run: true,
        force: false,
    };
    const FORCE: Options = Options {
        out_dir: None,
        dry_run: false,
        force: true,
    };

    #[test]
    fn preview_identifies_ignored_scripts_and_metadata_changes_without_writing() {
        let (root, pkg) = fixture("details");
        for file in ["helper.sh", "x-1.sh", "x-1-r1.sh", "x-2.sh"] {
            fs::write(pkg.dir.join(file), "echo build\nfinalize\n").unwrap();
        }
        assert_eq!(
            ignored_scripts(&pkg, &pkg.scripts()),
            ["helper.sh", "x-1.sh"]
        );
        convert_package_with(&pkg, PREVIEW).unwrap();
        assert!(!pkg.has_config());

        let originals = [
            (
                BUILD_YAML,
                "versions: {list: [1]}\nfiles: {a: {size: 4}, b: {size: 2}, c: {size: 3}}\n",
            ),
            (METADATA_YAML, "files: {a: {size: 1}}\n"),
            (BUILD_TOML, "[versions]\nlist = ['3']\n"),
            (
                METADATA_TOML,
                "[files]\nb = { size = 1 }\nc = { size = 3 }\nd = { size = 5 }\n",
            ),
        ];
        for (name, text) in originals {
            fs::write(pkg.dir.join(name), text).unwrap();
        }
        let (_, yaml) = read_yaml(&pkg).unwrap();
        assert_eq!(yaml.files["a"].size, 1);
        assert_eq!(
            metadata_changes(&pkg.read_metadata().unwrap(), &yaml),
            ["add a", "update b", "remove d"]
        );
        assert_eq!(convert_all_with(&root, PREVIEW), (0, 0));
        assert_eq!(migrate_all_with(&root, PREVIEW), (1, 0));
        migrate_package_with(
            &pkg,
            Options {
                force: true,
                ..PREVIEW
            },
        )
        .unwrap();
        let same = Options {
            out_dir: Some(root.clone()),
            ..PREVIEW
        };
        assert!(migrate_package_with(&pkg, same).is_err());
        for (name, text) in originals {
            assert_eq!(fs::read_to_string(pkg.dir.join(name)).unwrap(), text);
        }
        assert_eq!(fs::read_dir(&pkg.dir).unwrap().count(), 8);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn review_tree_preserves_the_source_and_respects_preview_and_force() {
        let (root, pkg) = fixture("review");
        let dir = root.join("review");
        let output = Options {
            out_dir: Some(dir.clone()),
            ..Options::default()
        };
        let preview = Options {
            dry_run: true,
            ..output.clone()
        };
        let force = Options {
            force: true,
            ..output.clone()
        };
        fs::write(
            pkg.dir.join("x-1.sh"),
            "cd $S\nmake\nmake install\nfinalize\n",
        )
        .unwrap();
        assert_eq!(convert_all_with(&root, preview.clone()), (1, 0));
        assert!(!dir.exists());
        assert_eq!(convert_all_with(&root, output.clone()), (1, 0));
        let copy = Package::find(&dir, "cat/x").unwrap();
        assert_eq!(copy.current_version().as_deref(), Some("1"));
        assert!(!pkg.has_config());
        assert_eq!(convert_all_with(&root, output.clone()), (0, 1));
        assert_eq!(convert_all_with(&root, force.clone()), (1, 0));
        fs::write(pkg.dir.join(BUILD_YAML), "versions: {list: [2.10]}\n").unwrap();
        fs::write(pkg.dir.join(METADATA_YAML), "files: {a: {size: 5}}\n").unwrap();
        let original = read_yaml(&pkg).unwrap();
        assert_eq!(migrate_all_with(&root, preview), (1, 0));
        assert_eq!(copy.current_version().as_deref(), Some("1"));
        assert_eq!(migrate_all_with(&root, output), (0, 1));
        assert!(!copy.dir.join(METADATA_TOML).exists());
        assert_eq!(migrate_all_with(&root, force), (1, 0));
        assert_eq!(copy.read_config().unwrap(), original.0);
        assert_eq!(copy.read_metadata().unwrap(), original.1);
        let same = Options {
            out_dir: Some(root.clone()),
            ..FORCE
        };
        assert!(migrate_package_with(&pkg, same).is_err());
        assert!(pkg.has_yaml() && !pkg.dir.join(METADATA_TOML).exists());
        assert_eq!(read_yaml(&pkg).unwrap(), original);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conflicts_preview_and_metadata_round_trip() {
        let (root, pkg) = fixture("migration");
        let by = pkg.dir.join(BUILD_YAML);
        let my = pkg.dir.join(METADATA_YAML);
        let bt = pkg.dir.join(BUILD_TOML);
        let mt = pkg.dir.join(METADATA_TOML);
        fs::write(
            &by,
            "versions: {list: [1.1, 1.10], stable: 1.10}\nbuild: [{version: 1.10}]\n",
        )
        .unwrap();
        fs::write(
            &my,
            "files: {source: {size: 3, hashes: {sha256: '0123'}}}\n",
        )
        .unwrap();
        let expected = read_yaml(&pkg).unwrap();
        assert_eq!(migrate_all_with(&root, PREVIEW), (1, 0));
        assert!(!bt.exists() && !mt.exists());
        fs::write(&mt, "# current metadata").unwrap();
        assert!(migrate_package(&pkg).is_err());
        assert!(!bt.exists());
        assert_eq!(fs::read_to_string(&mt).unwrap(), "# current metadata");
        fs::write(&bt, "# current recipe").unwrap();
        assert_eq!(migrate_all(&root), (0, 1));
        assert_eq!(fs::read_to_string(&bt).unwrap(), "# current recipe");
        assert!(my.exists() && by.exists());
        migrate_package_with(&pkg, FORCE).unwrap();
        assert!(!my.exists() && !by.exists());
        let actual = pkg.read_config().unwrap();
        assert_eq!(actual.versions.as_ref().unwrap().list, ["1.1", "1.10"]);
        assert_eq!(actual, expected.0);
        assert_eq!(pkg.read_metadata().unwrap(), expected.1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rollback_on_publish_error() {
        let (root, pkg) = fixture("rollback");
        let mt = pkg.dir.join(METADATA_TOML);
        // Renaming over a directory fails after publishing metadata.
        assert!(publish(&pkg.dir, "new", &mt, Some("new")).is_err());
        assert!(!mt.exists());
        fs::write(&mt, "original").unwrap();
        assert!(publish(&pkg.dir, "new", &mt, Some("new")).is_err());
        assert_eq!(fs::read_to_string(&mt).unwrap(), "original");
        assert_eq!(fs::read_dir(&pkg.dir).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conversion_preserves_recipes_and_fails_on_partial_input() {
        let (root, pkg) = fixture("scripts");
        let bt = pkg.dir.join(BUILD_TOML);
        fs::write(
            pkg.dir.join("x-1.sh"),
            "cd $S\nmake\nmake install\nfinalize\n",
        )
        .unwrap();
        assert_eq!(convert_all_with(&root, PREVIEW), (1, 0));
        assert!(!bt.exists());
        fs::write(pkg.dir.join("x-2.sh"), [255]).unwrap();
        assert_eq!(convert_all_with(&root, Options::default()), (0, 1));
        assert!(!bt.exists());
        fs::remove_file(pkg.dir.join("x-2.sh")).unwrap();
        let yaml = pkg.dir.join(BUILD_YAML);
        fs::write(&yaml, "versions: {list: ['2']}").unwrap();
        assert_eq!(convert_all_with(&root, FORCE), (0, 0));
        assert!(convert_package_with(&pkg, FORCE).is_err());
        assert!(!bt.exists());
        migrate_package(&pkg).unwrap();
        assert!(convert_package(&pkg).is_err());
        assert_eq!(convert_all_with(&root, FORCE), (0, 0));
        assert_eq!(pkg.current_version().as_deref(), Some("2"));
        convert_package_with(&pkg, FORCE).unwrap();
        assert_eq!(pkg.current_version().as_deref(), Some("1"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_yaml_recipe_is_read_and_its_metadata_kept_in_yaml() {
        let dir = std::env::temp_dir().join(format!("apkg-build-yaml-{}", std::process::id()));
        let pd = dir.join("sys-apps/ed");
        fs::create_dir_all(&pd).unwrap();
        fs::write(
            pd.join(BUILD_YAML),
            "versions:\n  list:\n    - \"1.20\"\n  stable: \"1.20\"\nbuild:\n  - version: '*'\n    source: https://x/${P}.tar.lz\n",
        )
        .unwrap();
        fs::write(
            pd.join(METADATA_YAML),
            "files:\n    ed-1.20.tar.lz:\n        size: 3\n        added: 0001-01-01T00:00:00Z\n        hashes:\n            sha1: aa\n",
        )
        .unwrap();
        let pkg = Package::find(&dir, "sys-apps/ed").unwrap();
        assert!(pkg.has_yaml() && pkg.has_config());
        let cfg = pkg.read_config().unwrap();
        assert_eq!(cfg.build[0].source, ["https://x/${P}.tar.lz"]);
        let mut meta = pkg.read_metadata().unwrap();
        assert_eq!(meta.files["ed-1.20.tar.lz"].added, None);
        meta.files.insert(
            "ed-1.21.tar.lz".into(),
            FileInfo {
                size: 5,
                added: Some("2026-12-12T00:00:00Z".into()),
                hashes: [("sha256".to_string(), "bb".to_string())].into(),
            },
        );
        pkg.save_metadata(&meta).unwrap();
        assert!(!pkg.dir.join(METADATA_TOML).exists());
        let text = fs::read_to_string(pd.join(METADATA_YAML)).unwrap();
        assert!(
            text.contains("\n    ed-1.21.tar.lz:\n        size: 5\n"),
            "{text}"
        );
        assert_eq!(pkg.read_metadata().unwrap().files.len(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }
}
