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

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::Deserialize;

use crate::info;
use crate::recipe::{
    BUILD_TOML, BUILD_YAML, BuildConfig, FileInfo, Instructions, METADATA_TOML, METADATA_YAML,
    Metadata, Package, Versions, all_packages, strip_revision, write_atomic,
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
    let same =
        |a: &Instructions, b: &Instructions| toml::to_string(a).ok() == toml::to_string(b).ok();
    let mut build: Vec<Instructions> = Vec::new();
    if let Some((_, latest, _)) = by_version.last() {
        for (v, i, _) in &by_version[..by_version.len() - 1] {
            if !same(i, latest) {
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

/// Write `build.toml` for a package from its shell scripts.
pub fn convert_package(pkg: &Package) -> Result<(), String> {
    convert_scripts(pkg).map(|_| ())
}

/// [`convert_package`], telling whether it was all declarative.
fn convert_scripts(pkg: &Package) -> Result<bool, String> {
    let scripts = pkg.scripts();
    if scripts.is_empty() {
        return Err("no shell scripts found".into());
    }
    let texts: Vec<(String, String)> = scripts
        .iter()
        .filter_map(|s| match fs::read_to_string(&s.path) {
            Ok(t) => Some((s.version.clone(), t)),
            Err(e) => {
                info!("Warning: failed to read {}: {e}", s.path.display());
                None
            }
        })
        .collect();
    if texts.is_empty() {
        return Err("no readable shell scripts".into());
    }
    let (cfg, declarative) = config_from_scripts(&texts);
    let text = toml::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
    let p = pkg.dir.join(BUILD_TOML);
    write_atomic(&p, text.as_bytes()).map_err(|e| format!("{}: {e}", p.display()))?;
    info!(
        "Created {}{}",
        p.display(),
        if declarative {
            ""
        } else {
            " (some scripts kept as a `script` hook)"
        }
    );
    Ok(declarative)
}

/// Convert every package with scripts and no `build.toml`; `limit` 0 is all.
pub fn convert_all(repo: &Path, limit: usize) {
    let (mut converted, mut declarative) = (0, 0);
    for pkg in all_packages(repo) {
        if pkg.has_toml() || pkg.scripts().is_empty() {
            continue;
        }
        info!("Converting {}...", pkg.full_name);
        match convert_scripts(&pkg) {
            Ok(d) => {
                converted += 1;
                declarative += usize::from(d);
            }
            Err(e) => info!("  Error: {e}"),
        }
        if limit > 0 && converted >= limit {
            break;
        }
    }
    info!(
        "Converted {converted} packages: {declarative} declaratively, {} with scripts kept as hooks",
        converted - declarative
    );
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
pub fn read_yaml(pkg: &Package) -> Result<(BuildConfig, Metadata), String> {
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
        meta.files
            .extend(m.files.into_iter().map(|(k, v)| (k, v.into())));
    }
    let cfg = BuildConfig {
        versions: y.versions,
        build: y.build.into_iter().map(|i| i.0).collect(),
    };
    Ok((cfg, meta))
}

/// `meta` as `metadata.yaml`, in the Go tool's layout (four-space indents).
pub fn yaml_metadata(meta: &Metadata) -> Result<String, String> {
    let text = serde_yaml::to_string(meta).map_err(|e| e.to_string())?;
    Ok(text
        .lines()
        .map(|l| {
            let indent = l.len() - l.trim_start_matches(' ').len();
            format!("{}{}\n", " ".repeat(indent * 2), &l[indent..])
        })
        .collect())
}

/// Replace a package's `build.yaml` (and `metadata.yaml`) with `build.toml`
/// and `metadata.toml`.
pub fn migrate_package(pkg: &Package) -> Result<(), String> {
    let by = pkg.dir.join(BUILD_YAML);
    let my = pkg.dir.join(METADATA_YAML);
    let (cfg, meta) = read_yaml(pkg)?;
    let toml_text = toml::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
    // check it reads back the same before replacing anything
    let back: BuildConfig = toml::from_str(&toml_text).map_err(|e| format!("round trip: {e}"))?;
    if back != cfg {
        return Err("round trip through TOML changed the recipe".into());
    }
    write_atomic(&pkg.dir.join(BUILD_TOML), toml_text.as_bytes()).map_err(|e| e.to_string())?;
    if !meta.files.is_empty() {
        pkg.save_metadata(&meta).map_err(|e| e.to_string())?;
    }
    fs::remove_file(&by).map_err(|e| e.to_string())?;
    if my.exists() {
        fs::remove_file(&my).map_err(|e| e.to_string())?;
    }
    info!(
        "Migrated {}: {BUILD_TOML}{}",
        pkg.full_name,
        if meta.files.is_empty() {
            String::new()
        } else {
            format!(", {METADATA_TOML}")
        }
    );
    Ok(())
}

/// Migrate every package that has a `build.yaml`; returns (done, failed).
pub fn migrate_all(repo: &Path) -> (usize, usize) {
    let (mut ok, mut failed) = (0, 0);
    for pkg in all_packages(repo) {
        if !pkg.dir.join(BUILD_YAML).exists() {
            continue;
        }
        match migrate_package(&pkg) {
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
