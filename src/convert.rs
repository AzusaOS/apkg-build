//! Converters to `build.toml`:
//!
//! * [`convert_package`]: from `{name}-{version}.sh` scripts, by recognizing
//!   the usual `common/init.sh` calls (`get`, `doconf`, `docmake`,
//!   `importpkg`, `apatch`, …). Heuristic: the result needs review, and the
//!   scripts themselves stay buildable as they are.
//! * [`migrate_package`]: from the former `build.yaml` / `metadata.yaml`,
//!   losslessly.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::Deserialize;

use crate::info;
use crate::recipe::{
    BUILD_TOML, BUILD_YAML, BuildConfig, FileInfo, Instructions, METADATA_TOML, METADATA_YAML,
    Metadata, Package, Versions, all_packages, write_atomic,
};

/// What a build script does, as far as it can be told.
#[derive(Debug, Default)]
struct ShellScript {
    version: String,
    source_url: String,
    engine: String,
    options: Vec<String>,
    arguments: Vec<String>,
    import: Vec<String>,
    patches: Vec<String>,
    env: Vec<String>,
    configure_pre: Vec<String>,
    compile_pre: Vec<String>,
    install_post: Vec<String>,
}

fn parse_shell_script(version: &str, text: &str) -> ShellScript {
    let mut s = ShellScript {
        version: version.to_string(),
        ..ShellScript::default()
    };
    let lines: Vec<&str> = text.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with("source ")
            || line == "acheck"
        {
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("get ")
            .or_else(|| line.strip_prefix("download "))
        {
            s.source_url = rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches('"')
                .to_string();
        } else if let Some(rest) = line.strip_prefix("importpkg ") {
            s.import.extend(rest.split_whitespace().map(String::from));
        } else if line.starts_with("apatch ") {
            s.patches.extend(filesdir_refs(line));
        } else if line.starts_with("patch ") && line.contains('<') {
            if let Some(p) = line
                .split_once('<')
                .and_then(|(_, r)| filesdir_refs(r).into_iter().next())
            {
                s.patches.push(p);
            }
        } else if let Some(rest) = line.strip_prefix("doconflight") {
            s.engine = "autoconf".into();
            s.options.push("light".into());
            s.arguments.extend(split_args(rest));
        } else if let Some(rest) = line.strip_prefix("doconf213") {
            s.engine = "autoconf".into();
            s.options.push("213".into());
            s.arguments.extend(split_args(rest));
        } else if let Some(rest) = line.strip_prefix("doconf") {
            s.engine = "autoconf".into();
            s.arguments.extend(split_args(rest));
        } else if let Some(p) = line.find("docmake") {
            s.engine = "cmake".into();
            if let Some(root) = line.split_once("CMAKE_ROOT=").map(|(_, r)| r) {
                let root = root.trim_start_matches(['"', '\'']);
                let end = root.find(['"', '\'', ' ', '\t']).unwrap_or(root.len());
                s.env.push(format!("CMAKE_ROOT={}", &root[..end]));
            }
            s.arguments.extend(split_args(&line[p + "docmake".len()..]));
        } else if let Some(rest) = line.strip_prefix("domeson") {
            s.engine = "meson".into();
            s.arguments.extend(split_args(rest));
        } else if line == "aautoreconf" || line.starts_with("aautoreconf ") {
            s.options.push("autoreconf".into());
        } else if let Some(rest) = line.strip_prefix("export ") {
            s.env.push(rest.to_string());
        } else if line.starts_with("sed ") {
            s.configure_pre.push(line.to_string());
        } else if line.starts_with("ln ") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3
                && let Some((dir, _)) = parts[parts.len() - 1].rsplit_once('/')
                && !dir.is_empty()
            {
                s.configure_pre.push(format!("mkdir -p {dir}"));
            }
            s.configure_pre.push(line.to_string());
        } else if line.starts_with("make ") && !line.contains("install") {
            if !line.starts_with("make -j") {
                s.compile_pre.push(line.to_string());
            }
        } else if line == "finalize"
            || line.starts_with("cd ")
            || line == "make"
            || line.starts_with("make install")
        {
            // what the engine does anyway
        } else if i > lines.len() / 2
            && ["ln ", "mkdir ", "cp ", "mv ", "install "]
                .iter()
                .any(|p| line.starts_with(p))
        {
            s.install_post.push(line.to_string());
        }
    }
    if s.engine.is_empty() {
        s.engine = "auto".into();
    }
    s
}

/// The `files/` names referenced as `"${FILESDIR}/x"` / `$FILESDIR/x` in `s`.
fn filesdir_refs(s: &str) -> Vec<String> {
    let mut res = Vec::new();
    let mut rest = s;
    while let Some(p) = rest.find("$") {
        let after = &rest[p + 1..];
        let after = after
            .strip_prefix("{FILESDIR}/")
            .or_else(|| after.strip_prefix("FILESDIR/"));
        match after {
            Some(a) => {
                let end = a.find(['"', '\'', ' ', '\t']).unwrap_or(a.len());
                if end > 0 {
                    res.push(a[..end].to_string());
                }
                rest = &a[end..];
            }
            None => rest = &rest[p + 1..],
        }
    }
    res
}

/// Split shell words, quotes removed (no escapes, as recipes rarely need).
fn split_args(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    for c in s.trim().chars() {
        match (quote, c) {
            (None, '"' | '\'') => {
                quote = Some(c);
                any = true;
            }
            (Some(q), c) if c == q => quote = None,
            (None, ' ' | '\t') => {
                if any {
                    args.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            _ => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        args.push(cur);
    }
    args
}

fn generate_build_config(scripts: &[ShellScript]) -> BuildConfig {
    let versions: Vec<String> = scripts.iter().map(|s| s.version.clone()).collect();
    // the latest script is the template for all versions
    let latest = scripts.last().expect("at least one script");
    let i = Instructions {
        version: "*".into(),
        source: if latest.source_url.is_empty() {
            vec![]
        } else {
            vec![latest.source_url.clone()]
        },
        engine: if latest.engine == "auto" {
            String::new()
        } else {
            latest.engine.clone()
        },
        options: latest.options.clone(),
        arguments: latest.arguments.clone(),
        import: latest.import.clone(),
        patches: latest.patches.clone(),
        env: latest.env.clone(),
        configure_pre: latest.configure_pre.clone(),
        compile_pre: latest.compile_pre.clone(),
        install_post: latest.install_post.clone(),
        ..Instructions::default()
    };
    BuildConfig {
        versions: Some(Versions {
            stable: versions.last().cloned().unwrap_or_default(),
            list: versions,
        }),
        build: vec![i],
    }
}

/// Write `build.toml` for a package from its shell scripts.
pub fn convert_package(pkg: &Package) -> Result<(), String> {
    let scripts = pkg.scripts();
    if scripts.is_empty() {
        return Err("no shell scripts found".into());
    }
    let parsed: Vec<ShellScript> = scripts
        .iter()
        .filter_map(|s| match fs::read_to_string(&s.path) {
            Ok(t) => Some(parse_shell_script(&s.version, &t)),
            Err(e) => {
                info!("Warning: failed to read {}: {e}", s.path.display());
                None
            }
        })
        .collect();
    if parsed.is_empty() {
        return Err("no readable shell scripts".into());
    }
    let cfg = generate_build_config(&parsed);
    let text = toml::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
    let p = pkg.dir.join(BUILD_TOML);
    write_atomic(&p, text.as_bytes()).map_err(|e| format!("{}: {e}", p.display()))?;
    info!("Created {}", p.display());
    Ok(())
}

/// Convert every package with scripts and no `build.toml`; `limit` 0 is all.
pub fn convert_all(repo: &Path, limit: usize) {
    let mut converted = 0;
    for pkg in all_packages(repo) {
        if pkg.has_toml() || pkg.scripts().is_empty() {
            continue;
        }
        info!("Converting {}...", pkg.full_name);
        match convert_package(&pkg) {
            Ok(()) => converted += 1,
            Err(e) => info!("  Error: {e}"),
        }
        if limit > 0 && converted >= limit {
            break;
        }
    }
    info!("Converted {converted} packages");
}

// ---- build.yaml → build.toml ---------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct YamlConfig {
    versions: Option<Versions>,
    #[serde(default)]
    build: Vec<Instructions>,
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

/// `[[build]]` fields that are lists.
const LIST_FIELDS: &[&str] = &[
    "env",
    "import",
    "source",
    "source_script",
    "patches",
    "options",
    "arguments",
    "configure_pre",
    "configure_post",
    "compile_pre",
    "compile_post",
    "install_pre",
    "install_post",
    "post_load",
];

/// YAML read with every number taken as the string it was written as,
/// except file sizes. A number whose text can't be recovered exactly (an
/// unquoted `1.10`) is an error rather than a silent `1.1`.
fn yaml_value(text: &str) -> Result<serde_yaml::Value, String> {
    fn fix(v: &mut serde_yaml::Value, key: Option<&str>, text: &str) -> Result<(), String> {
        use serde_yaml::Value;
        match v {
            Value::Number(n) if key != Some("size") => {
                let s = n.to_string();
                if !contains_token(text, &s) {
                    return Err(format!(
                        "unquoted number {s} can't be converted exactly: quote it in the YAML"
                    ));
                }
                *v = Value::String(s);
            }
            Value::Sequence(seq) => {
                for x in seq {
                    fix(x, None, text)?;
                }
            }
            Value::Mapping(m) => {
                for (k, x) in m.iter_mut() {
                    // a single value where a list is expected: a list of one
                    if k.as_str().is_some_and(|k| LIST_FIELDS.contains(&k))
                        && matches!(x, Value::String(_) | Value::Number(_))
                    {
                        *x = Value::Sequence(vec![x.clone()]);
                    }
                    fix(x, k.as_str(), text)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    let mut v: serde_yaml::Value = serde_yaml::from_str(text).map_err(|e| e.to_string())?;
    fix(&mut v, None, text)?;
    Ok(v)
}

/// `tok` appears in `text` as a whole YAML scalar (not part of a longer one).
fn contains_token(text: &str, tok: &str) -> bool {
    text.match_indices(tok).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + tok.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '.')
            && !after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '.')
    })
}

/// A package's `build.yaml` recipe and its downloaded files (its `files`,
/// and `metadata.yaml`'s, which win), as `build.toml` would hold them.
pub fn read_yaml(pkg: &Package) -> Result<(BuildConfig, Metadata), String> {
    let by = pkg.dir.join(BUILD_YAML);
    let my = pkg.dir.join(METADATA_YAML);
    let text = fs::read_to_string(&by).map_err(|e| format!("{}: {e}", by.display()))?;
    let y: YamlConfig =
        serde_yaml::from_value(yaml_value(&text).map_err(|e| format!("{}: {e}", by.display()))?)
            .map_err(|e| format!("{}: {e}", by.display()))?;
    let mut meta = Metadata {
        files: y.files.into_iter().map(|(k, v)| (k, v.into())).collect(),
    };
    if my.exists() {
        let t = fs::read_to_string(&my).map_err(|e| format!("{}: {e}", my.display()))?;
        let m: YamlMeta =
            serde_yaml::from_value(yaml_value(&t).map_err(|e| format!("{}: {e}", my.display()))?)
                .map_err(|e| format!("{}: {e}", my.display()))?;
        // metadata.yaml wins: it's what the build kept up to date
        meta.files
            .extend(m.files.into_iter().map(|(k, v)| (k, v.into())));
    }
    let cfg = BuildConfig {
        versions: y.versions,
        build: y.build,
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
    if format!("{back:?}") != format!("{cfg:?}") {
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
    fn parses_a_typical_script() {
        let s = parse_shell_script(
            "1.3.1",
            r#"#/bin/sh
source "../../common/init.sh"

get http://zlib.net/${P}.tar.gz
acheck

cd "${T}"
importpkg sys-libs/zlib libpng
apatch "${FILESDIR}/fix-1.patch" "$FILESDIR/fix-2.patch"
doconflight --enable-shared "--with-x=a b"
make
make install DESTDIR=${D}

finalize
"#,
        );
        assert_eq!(s.source_url, "http://zlib.net/${P}.tar.gz");
        assert_eq!(s.engine, "autoconf");
        assert_eq!(s.options, ["light"]);
        assert_eq!(s.arguments, ["--enable-shared", "--with-x=a b"]);
        assert_eq!(s.import, ["sys-libs/zlib", "libpng"]);
        assert_eq!(s.patches, ["fix-1.patch", "fix-2.patch"]);
        let cfg = generate_build_config(&[s]);
        assert_eq!(cfg.versions.unwrap().stable, "1.3.1");
    }

    #[test]
    fn cmake_root() {
        let s = parse_shell_script("1", "CMAKE_ROOT=\"${S}/build/cmake\" docmake -DFOO=1\n");
        assert_eq!(s.engine, "cmake");
        assert_eq!(s.env, ["CMAKE_ROOT=${S}/build/cmake"]);
        assert!(s.arguments.contains(&"-DFOO=1".to_string()));
    }

    #[test]
    fn yaml_numbers_stay_exact() {
        let v =
            yaml_value("versions:\n  list:\n    - 3.3\n    - \"1.10\"\n  stable: 3.3\n").unwrap();
        let y: YamlConfig = serde_yaml::from_value(v).unwrap();
        assert_eq!(y.versions.unwrap().list, ["3.3", "1.10"]);
        assert!(yaml_value("versions:\n  list:\n    - 1.10\n").is_err());
        let v = yaml_value("build:\n  - version: '*'\n    source: https://x/y.tgz\n").unwrap();
        let y: YamlConfig = serde_yaml::from_value(v).unwrap();
        assert_eq!(y.build[0].source, ["https://x/y.tgz"]);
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
