//! Recipes: finding a package in the recipes repository, and reading what
//! it holds — `build.toml` (+ `metadata.toml`) or `{name}-{version}.sh`
//! scripts.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::util::{compare_versions, glob_match};

/// The build recipe file.
pub const BUILD_TOML: &str = "build.toml";
/// Downloaded files' sizes and hashes, maintained by the build.
pub const METADATA_TOML: &str = "metadata.toml";
/// The former recipe file, still built from where there's no `build.toml`
/// (`apkg-build migrate` converts it).
pub const BUILD_YAML: &str = "build.yaml";
/// The former `metadata.toml`, kept up to date for a `build.yaml` recipe.
pub const METADATA_YAML: &str = "metadata.yaml";

/// Top-level directories of the recipes repo that aren't categories.
pub(crate) const SKIP_DIRS: &[&str] = &["common", "azusa", "cross-arm64", "cross-mingw32"];

/// `build.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct BuildConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub versions: Option<Versions>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build: Vec<Instructions>,
}

/// `[versions]`: the versions that can be built.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Versions {
    #[serde(default)]
    pub list: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stable: String,
}

impl Versions {
    /// Use the stable release when the maintainer has specified one.
    pub(crate) fn preferred(&self) -> Option<&str> {
        if self.stable.is_empty() {
            self.latest()
        } else {
            Some(&self.stable)
        }
    }

    /// The greatest listed version, or the stable version for recipes
    /// without a list.
    pub fn latest(&self) -> Option<&str> {
        self.list
            .iter()
            .map(String::as_str)
            .max_by(|a, b| compare_versions(a, b))
            .or_else(|| (!self.stable.is_empty()).then_some(self.stable.as_str()))
    }
}

/// One `[[build]]` entry: how to build the versions matching `version`.
///
/// Hooks (`prepare`, `script`, `*_pre`, `*_post`, `post_load`) are shell
/// snippets, each run by bash with the recipes' `common/init.sh` helpers
/// loaded; in the TOML they may be a list of snippets or a single string.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Instructions {
    /// Glob the version must match (`*`, `1.*`).
    pub version: String,
    /// Exact set of subpackage names to produce (e.g. `core`, `libs`, `doc`).
    /// Required in strict mode. An empty list otherwise leaves discovery enabled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<String>,
    /// `KEY=value` assignments, in order (values are `$VAR`-expanded).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    /// Dependencies: `category/name[:version]`, a pkg-config name, an
    /// absolute path, or `X` (as `importpkg` takes them).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub import: Vec<String>,
    /// Source URLs; `URL -> name` saves under another name, `pypi[:name]`
    /// is the package's PyPI source release, `git+URL#ref` a git checkout.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source: Vec<String>,
    /// Shell snippets printing more source URLs, one per line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_script: Vec<String>,
    /// Patches from the package's `files/` (globs allowed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patches: Vec<String>,
    /// `autoconf`, `cmake`, `meson`, `make`, `python`, `perl`, `waf`,
    /// `none`, or `auto`/empty to detect.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub engine: String,
    /// Exact Python or Perl versions to build modules for, in helper order.
    /// An empty list keeps the checkout's defaults.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtimes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// Extra arguments for the engine's configure step (`make`: for both
    /// `make` and `make install`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<String>,
    /// Extra arguments for the compile command (`make`, `ninja`): targets,
    /// variables.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compile_args: Vec<String>,
    /// Extra arguments for the install command.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub install_args: Vec<String>,

    /// Run in `$S` once the sources are patched and imports done, before
    /// any engine step.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "one_or_many"
    )]
    pub prepare: Vec<String>,
    /// The build itself for engine `none` (in `$S`), between `compile_pre`
    /// and `compile_post`. Setting it with no engine means `none`.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "one_or_many"
    )]
    pub script: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "one_or_many"
    )]
    pub configure_pre: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "one_or_many"
    )]
    pub configure_post: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "one_or_many"
    )]
    pub compile_pre: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "one_or_many"
    )]
    pub compile_post: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "one_or_many"
    )]
    pub install_pre: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "one_or_many"
    )]
    pub install_post: Vec<String>,

    /// After archiving, load the packages into the sandbox's `/pkg/main`,
    /// run `post_load`, and archive again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archive_load: bool,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "one_or_many"
    )]
    pub post_load: Vec<String>,
}

/// A list of strings, or a single string as a list of one.
fn one_or_many<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(s) => vec![s],
        OneOrMany::Many(v) => v,
    })
}

impl Instructions {
    /// Validate output declarations after applying recipe conditionals.
    pub fn validate_outputs(&self, strict: bool) -> Result<(), String> {
        if strict && self.outputs.is_empty() {
            return Err(r#"strict mode requires declared outputs, e.g. outputs = ["core"]"#.into());
        }
        let mut seen = std::collections::HashSet::new();
        for name in &self.outputs {
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_+-".contains(&b))
            {
                return Err(format!("invalid subpackage name in outputs: {name:?}"));
            }
            if !seen.insert(name) {
                return Err(format!("duplicate subpackage in outputs: {name}"));
            }
        }
        Ok(())
    }

    pub fn has_option(&self, opt: &str) -> bool {
        self.options.iter().any(|o| o == opt)
    }
}

impl BuildConfig {
    /// The first `[[build]]` entry whose pattern matches `version`.
    pub fn instructions_for(&self, version: &str) -> Option<&Instructions> {
        self.build.iter().find(|i| glob_match(&i.version, version))
    }
}

/// `metadata.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Metadata {
    #[serde(default)]
    pub files: BTreeMap<String, FileInfo>,
}

/// A downloaded file's size, hashes and when it was first seen.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct FileInfo {
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<String>,
    #[serde(default)]
    pub hashes: BTreeMap<String, String>,
}

/// A package of the recipes repository.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Package {
    /// `category/name`.
    pub full_name: String,
    pub dir: PathBuf,
}

/// One `{name}-{version}.sh` build script.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Script {
    /// The version as named in the file, revision included (`1.2-r1`).
    pub version: String,
    pub path: PathBuf,
}

/// How a package is built.
#[derive(Debug)]
#[non_exhaustive]
pub enum Recipe {
    Toml(BuildConfig),
    Script(Script),
}

pub(crate) fn choose_script<'a>(
    scripts: &'a [Script],
    version: Option<&str>,
) -> Option<&'a Script> {
    match version {
        None => scripts.last(),
        Some(v) => scripts
            .iter()
            .rev()
            .find(|s| s.version == v || strip_revision(&s.version) == v),
    }
}

impl Package {
    /// Look `name` up in `repo`: `category/name`, or a bare name found in
    /// exactly one category.
    pub fn find(repo: &Path, name: &str) -> Result<Self, String> {
        let name = name.trim_end_matches('/');
        if name.contains('/') {
            let dir = repo.join(name);
            if dir.is_dir() {
                return Ok(Self {
                    full_name: name.to_string(),
                    dir,
                });
            }
            return Err(format!("not found: {name}"));
        }
        let mut found = Vec::new();
        let cats = fs::read_dir(repo).map_err(|e| format!("failed to list categories: {e}"))?;
        for cat in cats.flatten() {
            let cat_name = cat.file_name().to_string_lossy().into_owned();
            if cat_name.starts_with('.') {
                continue;
            }
            if cat.path().join(name).is_dir() {
                found.push(format!("{cat_name}/{name}"));
            }
        }
        found.sort();
        match found.len() {
            0 => Err(format!("not found: {name}")),
            1 => Ok(Self {
                dir: repo.join(&found[0]),
                full_name: found.remove(0),
            }),
            _ => Err(format!("found many options: {}", found.join(", "))),
        }
    }

    pub fn category(&self) -> &str {
        self.full_name.split_once('/').map_or("", |p| p.0)
    }

    pub fn name(&self) -> &str {
        self.full_name
            .split_once('/')
            .map_or(&self.full_name, |p| p.1)
    }

    pub fn has_toml(&self) -> bool {
        self.dir.join(BUILD_TOML).is_file()
    }

    /// A `build.yaml` and no `build.toml`: the recipe is read from YAML.
    pub fn has_yaml(&self) -> bool {
        !self.has_toml() && self.dir.join(BUILD_YAML).is_file()
    }

    /// A `build.toml` or `build.yaml`.
    pub fn has_config(&self) -> bool {
        self.has_toml() || self.has_yaml()
    }

    /// The package's build scripts, oldest version first.
    pub fn scripts(&self) -> Vec<Script> {
        let prefix = format!("{}-", self.name());
        let mut res: Vec<Script> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().into_string().ok()?;
                let version = n.strip_prefix(&prefix)?.strip_suffix(".sh")?.to_string();
                if version.is_empty() || !e.path().is_file() {
                    return None;
                }
                Some(Script {
                    version,
                    path: e.path(),
                })
            })
            .collect();
        res.sort_by(|a, b| compare_versions(&a.version, &b.version));
        res
    }

    /// The script building `version` (its version with or without the
    /// `-rN` revision), or the newest one.
    pub fn script(&self, version: Option<&str>) -> Option<Script> {
        choose_script(&self.scripts(), version).cloned()
    }

    /// How to build the package: `build.toml` unless `prefer_script` (or
    /// there is none), else the script for `version`.
    pub fn recipe(&self, version: Option<&str>, prefer_script: bool) -> Result<Recipe, String> {
        if self.has_config() && !prefer_script {
            return self.read_config().map(Recipe::Toml);
        }
        self.select_script(version, prefer_script)
            .map(Recipe::Script)
    }

    pub(crate) fn select_script(
        &self,
        version: Option<&str>,
        prefer_script: bool,
    ) -> Result<Script, String> {
        if let Some(s) = self.script(version) {
            return Ok(s);
        }
        match version {
            Some(v) => Err(format!(
                "{}: no build script for version {v}",
                self.full_name
            )),
            None if prefer_script => Err(format!("{}: no build scripts", self.full_name)),
            None => Err(format!(
                "{}: no {BUILD_TOML} and no build scripts",
                self.full_name
            )),
        }
    }

    /// The recipe: `build.toml`, else `build.yaml`.
    pub fn read_config(&self) -> Result<BuildConfig, String> {
        if self.has_yaml() {
            return crate::convert::read_yaml(self).map(|(c, _)| c);
        }
        let p = self.dir.join(BUILD_TOML);
        let s = fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        toml::from_str(&s).map_err(|e| format!("{}: {e}", p.display()))
    }

    /// Downloaded files' sizes and hashes: `metadata.toml`, or for a
    /// `build.yaml` recipe its `files` and `metadata.yaml`.
    pub fn read_metadata(&self) -> Result<Metadata, String> {
        if self.has_yaml() {
            return crate::convert::read_yaml(self).map(|(_, m)| m);
        }
        let p = self.dir.join(METADATA_TOML);
        match fs::read_to_string(&p) {
            Ok(s) => toml::from_str(&s).map_err(|e| format!("{}: {e}", p.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Metadata::default()),
            Err(e) => Err(format!("{}: {e}", p.display())),
        }
    }

    /// Serialize writers in this package directory. Hold the returned file
    /// across the whole read/modify/write operation and drop it to unlock.
    pub(crate) fn lock(&self) -> io::Result<fs::File> {
        let dir = fs::File::open(&self.dir)?;
        dir.lock()?;
        Ok(dir)
    }

    /// Write `meta`: to `metadata.toml`, or `metadata.yaml` for a
    /// `build.yaml` recipe.
    pub fn save_metadata(&self, meta: &Metadata) -> io::Result<()> {
        if self.has_yaml() {
            let s = crate::convert::yaml_metadata(meta).map_err(io::Error::other)?;
            return write_atomic(&self.dir.join(METADATA_YAML), s.as_bytes());
        }
        let s = toml::to_string_pretty(meta).map_err(io::Error::other)?;
        write_atomic(&self.dir.join(METADATA_TOML), s.as_bytes())
    }

    /// The version to compare with upstream, or `None` on a recipe error.
    /// Use [`Self::current_version_checked`] to distinguish the two.
    pub fn current_version(&self) -> Option<String> {
        self.current_version_checked().ok().flatten()
    }

    /// The stable or latest declarative version. Only script-only packages
    /// use their newest script's version without its revision.
    ///
    /// # Errors
    /// A declarative recipe is unreadable or has no upstream version.
    pub fn current_version_checked(&self) -> Result<Option<String>, String> {
        if self.has_config() {
            let config = self.read_config()?;
            let version = config
                .versions
                .as_ref()
                .and_then(Versions::preferred)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("{}: no versions defined", self.full_name))?;
            return Ok(Some(version.to_owned()));
        }
        Ok(self
            .scripts()
            .last()
            .map(|s| strip_revision(&s.version).to_string()))
    }

    /// `SOURCE_DATE_EPOCH` for a build from `file`: its last commit's time,
    /// else its modification time.
    pub(crate) fn epoch_of(&self, file: &Path) -> String {
        let out = Command::new("git")
            .args(["log", "-1", "--pretty=%ct", "--"])
            .arg(file.strip_prefix(&self.dir).unwrap_or(file))
            .current_dir(&self.dir)
            .output();
        if let Ok(o) = out
            && o.status.success()
        {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
        fs::metadata(file)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or_else(|| "0".to_string(), |d| d.as_secs().to_string())
    }
}

/// `1.2-r3` without its revision.
pub(crate) fn strip_revision(v: &str) -> &str {
    crate::util::split_revision(v).0
}

/// A completely written temporary file next to its destination. In a
/// migration, stage both outputs before publishing either one.
pub(crate) struct PendingWrite {
    path: PathBuf,
    tmp: PathBuf,
}

impl PendingWrite {
    pub(crate) fn new(path: &Path, data: &[u8]) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let tmp = path.with_file_name(format!(".apkg-build-{}-{id}.tmp", std::process::id()));
            let mut f = match fs::File::create_new(&tmp) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            };
            let pending = Self {
                path: path.to_owned(),
                tmp,
            };
            f.write_all(data)?;
            f.sync_all()?;
            return Ok(pending);
        }
    }

    pub(crate) fn commit(self) -> io::Result<()> {
        fs::rename(&self.tmp, &self.path)
    }
}

impl Drop for PendingWrite {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.tmp);
    }
}

/// Write `data` to `path` through a unique temporary file and a rename.
#[doc(hidden)]
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    PendingWrite::new(path, data)?.commit()
}

/// Package directories in the standard bulk categories.
pub fn all_packages(repo: &Path) -> Vec<Package> {
    discover(repo, &[]).unwrap_or_default()
}

/// Include normally skipped categories when explicitly requested by name.
pub(crate) fn discover(repo: &Path, filters: &[String]) -> Result<Vec<Package>, String> {
    let mut res = Vec::new();
    let dirs = |path: &Path| fs::read_dir(path).map_err(|e| format!("{}: {e}", path.display()));
    for cat in dirs(repo)? {
        let cat = cat.map_err(|e| format!("{}: {e}", repo.display()))?;
        let cname = cat.file_name().to_string_lossy().into_owned();
        let explicit = filters
            .iter()
            .any(|f| f.split_once('/').is_some_and(|(c, _)| c == cname));
        if cname.starts_with('.')
            || (!explicit && SKIP_DIRS.contains(&cname.as_str()))
            || !cat.path().is_dir()
        {
            continue;
        }
        if !filters.is_empty() && !explicit && filters.iter().all(|f| f.contains('/')) {
            continue;
        }
        for p in dirs(&cat.path())? {
            let p = p.map_err(|e| format!("{}: {e}", cat.path().display()))?;
            let pname = p.file_name().to_string_lossy().into_owned();
            if pname.starts_with('.') || !p.path().is_dir() {
                continue;
            }
            res.push(Package {
                full_name: format!("{cname}/{pname}"),
                dir: p.path(),
            });
        }
    }
    res.sort_by(|a, b| a.full_name.cmp(&b.full_name));
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_build_toml() {
        let c: BuildConfig = toml::from_str(
            r#"
[versions]
list = ["1.0", "1.2"]
stable = "1.2"

[[build]]
version = "1.*"
source = ["https://example.com/${P}.tar.gz"]
engine = "autoconf"
options = ["light"]
"#,
        )
        .unwrap();
        assert_eq!(c.versions.as_ref().unwrap().latest(), Some("1.2"));
        let i = c.instructions_for("1.2").unwrap();
        assert!(i.has_option("light"));
        assert!(c.instructions_for("2.0").is_none());
        assert!(toml::from_str::<BuildConfig>("bogus = 1").is_err());
    }

    #[test]
    fn output_names_are_optional_and_round_trip() {
        let mut i: Instructions = toml::from_str(r#"version = "*""#).unwrap();
        assert!(!toml::to_string(&i).unwrap().contains("outputs"));
        i.validate_outputs(false).unwrap();
        assert!(i.validate_outputs(true).is_err());
        i.outputs = vec!["core".into(), "doc".into()];
        i.validate_outputs(true).unwrap();
        assert_eq!(
            toml::from_str::<Instructions>(&toml::to_string(&i).unwrap()).unwrap(),
            i
        );
        for invalid in ["core", "core.1", "", "any/name", "*"] {
            i.outputs[1] = invalid.into();
            assert!(i.validate_outputs(false).is_err(), "{invalid}");
        }
    }

    #[test]
    fn hooks_are_a_string_or_a_list() {
        let c: BuildConfig = toml::from_str(
            r#"
[[build]]
version = "*"
engine = "make"
compile_args = ["lib"]
install_args = ["PREFIX=/x"]
prepare = "sed -i -e s/a/b/ Makefile"
install_post = ["a", "b"]
script = '''
make lib
install -D x "$D/x"
'''
"#,
        )
        .unwrap();
        let i = &c.build[0];
        assert_eq!(i.prepare, ["sed -i -e s/a/b/ Makefile"]);
        assert_eq!(i.install_post, ["a", "b"]);
        assert_eq!(i.script, ["make lib\ninstall -D x \"$D/x\"\n"]);
        assert_eq!(i.compile_args, ["lib"]);
        // written back as lists, and read again the same
        let back: BuildConfig = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(back.build[0].prepare, i.prepare);
        assert_eq!(back.build[0].script, i.script);
        assert!(toml::from_str::<BuildConfig>("[[build]]\nversion = \"*\"\nprepare = 1").is_err());
    }

    #[test]
    fn latest_is_independent_of_list_order() {
        let mut v = Versions {
            list: vec!["2.0-rc1".into(), "2.0".into(), "1.9".into()],
            stable: "1.9".into(),
        };
        assert_eq!(v.latest(), Some("2.0"));
        v.list.clear();
        assert_eq!(v.latest(), Some("1.9"));
        assert_eq!(Versions::default().latest(), None);
    }

    #[test]
    fn script_selection_never_falls_back_to_toml() {
        let dir = std::env::temp_dir().join(format!("apkg-recipe-script-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let pkg = Package {
            full_name: "cat/x".into(),
            dir,
        };
        fs::write(pkg.dir.join(BUILD_TOML), "[versions]\nlist = [\"1\"]").unwrap();
        assert!(pkg.recipe(None, true).is_err());
        fs::write(pkg.dir.join("x-1.sh"), "").unwrap();
        assert!(pkg.recipe(Some("2"), true).is_err());
        assert!(matches!(pkg.recipe(None, true), Ok(Recipe::Script(_))));
        assert!(matches!(pkg.recipe(None, false), Ok(Recipe::Toml(_))));
        fs::remove_dir_all(pkg.dir).unwrap();
    }

    #[test]
    fn pending_writes_do_not_interfere() {
        let dir = std::env::temp_dir().join(format!("apkg-pending-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let output = dir.join(METADATA_TOML);
        let first = PendingWrite::new(&output, b"one").unwrap();
        let second = PendingWrite::new(&output, b"two").unwrap();
        assert!(!output.exists());
        first.commit().unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"one");
        second.commit().unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"two");
        drop(PendingWrite::new(&output, b"cancel").unwrap());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn revisions() {
        assert_eq!(strip_revision("1.2-r3"), "1.2");
        assert_eq!(strip_revision("1.2-rc3"), "1.2-rc3");
        assert_eq!(strip_revision("1.2"), "1.2");
    }
}
