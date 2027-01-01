//! Inspect the selected recipe without running a guest, evaluating scripts,
//! fetching sources or changing the checkout.
mod matrix;
pub use matrix::{CheckResult, Selection, Source, check_many};

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use crate::Settings;
use crate::build::{Definition, Inputs, apply_env};
use crate::plan::{Layout, PHASES};
use crate::recipe::{Package, Script};
use crate::util::shell_quote;

/// Validate the selected recipe and version using local files only.
///
/// For scripts this checks selection and readability. For declarative recipes
/// it also checks the matching build rule, metadata, options, environment,
/// static sources and patch files after evaluating conditionals. Runtime
/// effects of extraction, imports, scripts and hooks are outside this check.
/// With [`Settings::offline`], also verify every static source locally.
///
/// # Errors
/// The target or selected recipe is invalid.
pub fn check(repo: &Path, name: &str, settings: &Settings) -> Result<(), String> {
    let pkg = Package::find(repo, name)?;
    settings.target()?;
    if !settings.prefer_script && pkg.has_config() {
        checked_definition(
            &pkg,
            settings,
            &Inputs::read(&pkg)?,
            &mut crate::distfiles::Checks::default(),
        )?;
    } else {
        checked_script(
            &pkg.select_script(settings.version.as_deref(), settings.prefer_script)?,
            settings,
        )?;
    }
    Ok(())
}

fn checked_definition(
    pkg: &Package,
    settings: &Settings,
    inputs: &Inputs,
    checks: &mut crate::distfiles::Checks,
) -> Result<Definition, String> {
    let def = inputs.resolve(pkg, settings, true)?;
    checks.verify(pkg, settings, &def)?;
    Ok(def)
}

fn checked_script(script: &Script, settings: &Settings) -> Result<(), String> {
    check_script(script, settings)?;
    if settings.offline {
        return Err("a raw script determines downloads at build time, cannot verify cache".into());
    }
    Ok(())
}

fn check_script(script: &Script, settings: &Settings) -> Result<(), String> {
    if settings.strict || settings.upload_sources {
        return Err("strict verification and source uploads require a declarative recipe".into());
    }
    std::fs::File::open(&script.path).map_err(|e| format!("{}: {e}", script.path.display()))?;
    Ok(())
}

fn root_name(settings: &Settings) -> &str {
    if settings.unsigned_root {
        "unsigned packages only"
    } else {
        settings.bootstrap.as_deref().unwrap_or("AzusaOS")
    }
}

/// A preview of the selected recipe. Hooks and extraction can change the
/// variables and the eventual command arguments.
#[derive(Debug, serde::Serialize)]
#[non_exhaustive]
pub struct Preview {
    pub package: String,
    pub version: String,
    pub target: String,
    pub root: String,
    pub unsigned: Vec<std::path::PathBuf>,
    pub bootstrap_packages: Vec<String>,
    #[serde(flatten)]
    pub selection: Selection,
    /// The selected declarative rule after conditional filtering.
    pub instructions: Option<crate::recipe::Instructions>,
    pub variables: BTreeMap<String, String>,
    /// Only the engine phases. Auto-detected engines and scripts are deferred.
    pub steps: Vec<PlannedStep>,
    pub finalization: Vec<&'static str>,
}

pub use crate::plan::{Phase, Step};

/// One operation in the engine's execution order.
#[derive(Debug, serde::Serialize)]
#[non_exhaustive]
pub struct PlannedStep {
    pub phase: Phase,
    #[serde(flatten)]
    pub step: Step,
}

/// Resolve an inspectable plan without running the recipe. The CLI exposes
/// this data as `plan --json`.
///
/// # Errors
/// As for [`check`].
pub fn preview(repo: &Path, name: &str, settings: &Settings) -> Result<Preview, String> {
    let pkg = Package::find(repo, name)?;
    let target = settings.target()?;
    let mut steps = Vec::new();
    let mut finalization = Vec::new();
    let (version, selection, instructions, variables) =
        if !settings.prefer_script && pkg.has_config() {
            let def = Inputs::read(&pkg)?.resolve(&pkg, settings, false)?;
            let (src, vars) = initial_variables(&def);
            let mut current = vars.clone();
            let i = &def.i;
            if i.engine != "auto" {
                for phase in PHASES {
                    let layout = Layout {
                        i,
                        vars: &current,
                        prefix: format!("/pkg/main/{}", def.vars["PKG"]),
                        pvrf: &def.vars["PVRF"],
                        src: &src,
                        temp: &def.vars["T"],
                        dist: &def.vars["D"],
                        base: &def.base,
                        chost: &def.vars["CHOST"],
                        libsuffix: &def.vars["LIBSUFFIX"],
                        ncpus: def.ncpus,
                    };
                    for step in layout.phase(&i.engine, phase)? {
                        if let Step::Set { key, value } = &step {
                            current.insert(key.clone(), value.clone());
                        }
                        steps.push(PlannedStep { phase, step });
                    }
                }
            }
            if i.engine == "auto" {
                finalization.push("deferred");
            } else if i.engine != "python" {
                if !i.has_option("no_fixelf") {
                    finalization.push("fixelf");
                }
                if !i.has_option("no_organize") {
                    finalization.push("organize");
                }
            }
            finalization.push("archive");
            if i.archive_load && !i.post_load.is_empty() {
                finalization.extend(["load_archive", "post_load", "archive"]);
            }
            (
                def.vars["PV"].clone(),
                Selection::from_definition(&pkg, &def),
                Some(def.i),
                vars.into_iter().collect(),
            )
        } else {
            let script = pkg.select_script(settings.version.as_deref(), settings.prefer_script)?;
            check_script(&script, settings)?;
            let vars = BTreeMap::from([(
                "SOURCE_DATE_EPOCH".into(),
                crate::script::epoch(&pkg, &script, settings),
            )]);
            (
                script.version.clone(),
                Selection::script(&script),
                None,
                vars,
            )
        };
    Ok(Preview {
        package: pkg.full_name,
        version,
        target: target.platform,
        root: root_name(settings).into(),
        unsigned: settings.unsigned.clone(),
        bootstrap_packages: settings.bootstrap_packages.clone(),
        selection,
        instructions,
        variables,
        steps,
        finalization,
    })
}

fn initial_variables(def: &Definition) -> (String, HashMap<String, String>) {
    let i = &def.i;
    let mut vars = def.vars.clone();
    apply_env(&mut vars, &i.env);
    let known_dir = i.source_script.is_empty()
        && def
            .sources
            .iter()
            .all(|(_, file)| file.is_some() && i.has_option("no_extract"));
    // Extraction can change S. Display its name in commands while unknown.
    let src = vars
        .get("S")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| {
            if known_dir {
                def.vars["WORKDIR"].clone()
            } else {
                "${S}".into()
            }
        });
    vars.clone_from(&def.vars);
    vars.insert("S".into(), src.clone());
    apply_env(&mut vars, &i.env);
    let dir = vars
        .get("S")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or(src);
    (dir, vars)
}

/// Check a recipe and return a human-readable build preview.
///
/// # Errors
/// As for [`check`].
pub fn plan(repo: &Path, name: &str, settings: &Settings) -> Result<String, String> {
    let plan = preview(repo, name, settings)?;
    let mut lines = vec![
        format!("Package  {}", plan.package),
        format!("Target   {}", plan.target),
        format!("Root     {}", plan.root),
    ];
    for path in &plan.unsigned {
        lines.push(format!("Unsigned {}", path.display()));
    }
    for tool in &plan.bootstrap_packages {
        lines.push(format!("Extra tool  {tool}"));
    }
    let file = plan.selection.recipe.display();
    let Some(i) = &plan.instructions else {
        lines.push(format!("Version  {}", plan.version));
        lines.push(format!("Script   {file}"));
        lines.push(format!(
            "SOURCE_DATE_EPOCH={}",
            plan.variables["SOURCE_DATE_EPOCH"]
        ));
        lines.push("The script determines sources and commands at build time.".into());
        return Ok(lines.join("\n"));
    };
    lines.push(format!("Version  {} (rule {})", plan.version, i.version));
    lines.push(format!("Recipe   {file}"));
    lines.push(format!("Engine   {}", i.engine));
    if !i.outputs.is_empty() {
        lines.push(format!("Outputs  {}", i.outputs.join(" ")));
    }
    if !i.options.is_empty() {
        lines.push(format!("Options  {}", i.options.join(" ")));
    }
    for entry in &plan.selection.sources {
        let source = &entry.source;
        let note = if source.starts_with("git+") {
            "git checkout".to_string()
        } else if source == "pypi" || source.starts_with("pypi:") {
            "PyPI source distribution".into()
        } else {
            let name = entry.file.as_deref().unwrap_or_default();
            match entry.size {
                Some(size) => format!("{name}, {size} bytes, {} hashes", entry.hashes.len()),
                None => format!("{name}, no metadata"),
            }
        };
        lines.push(format!("Source   {source} ({note})"));
    }
    for script in &i.source_script {
        lines.push(format!("Source script (deferred)  {script}"));
    }
    for patch in &i.patches {
        lines.push(format!("Patch    files/{patch}"));
    }
    if i.engine == "auto" {
        lines.push("  Detect engine in $S after extracting and patching sources.".into());
    }
    for dep in &i.import {
        lines.push(format!("Import   {dep}"));
    }
    lines
        .push("\nInitial variables (extraction, imports and hook exports can change these)".into());
    for (k, value) in &plan.variables {
        lines.push(format!("  {k}={}", shell_quote(value)));
    }

    lines.push("\nBuild steps using initial values".into());
    for (field, values) in [
        ("runtimes", &i.runtimes),
        ("arguments", &i.arguments),
        ("compile_args", &i.compile_args),
        ("install_args", &i.install_args),
    ] {
        if !values.is_empty() {
            lines.push(format!("  {field} = {values:?}"));
        }
    }
    for hook in &i.prepare {
        lines.push(format!("  prepare  {hook}"));
    }
    if i.engine == "auto" {
        lines.push("  Commands depend on the detected engine.".into());
        for (field, scripts) in [
            ("configure_pre", &i.configure_pre),
            ("configure_post", &i.configure_post),
            ("compile_pre", &i.compile_pre),
            ("compile_post", &i.compile_post),
            ("install_pre", &i.install_pre),
            ("install_post", &i.install_post),
        ] {
            for script in scripts {
                lines.push(format!("  {field}  {script}"));
            }
        }
    }
    for PlannedStep { step, .. } in plan.steps {
        match step {
            Step::Run { dir, argv } => {
                let cmd = argv
                    .iter()
                    .map(|a| shell_quote(a))
                    .collect::<Vec<_>>()
                    .join(" ");
                lines.push(format!("  [{dir}] {cmd}"));
            }
            Step::Hooks { dir, scripts } => {
                for script in scripts {
                    lines.push(format!("  [{dir}] hook  {script}"));
                }
            }
            Step::Set { key, value } => {
                lines.push(format!("  set {key}={value}"));
            }
            Step::Write { path, .. } => lines.push(format!("  write {path}")),
            Step::Gnuconfig => lines.push("  Update config.sub and config.guess".into()),
        }
    }
    for step in plan.finalization {
        match step {
            "deferred" => lines.push("  Finalization depends on the detected engine.".into()),
            "load_archive" => lines.push("  load archive".into()),
            "post_load" => {
                for hook in &i.post_load {
                    lines.push(format!("  post_load  {hook}"));
                }
            }
            step => lines.push(format!("  {step}")),
        }
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, UNIX_EPOCH};

    struct Fixture {
        root: PathBuf,
        settings: Settings,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("apkg-inspect-{label}-{}", std::process::id()));
            fs::create_dir(&root).unwrap();
            fs::create_dir_all(root.join("test/foo")).unwrap();
            let mut settings = Settings::new("amd64");
            settings.jobs = Some(2);
            settings.cache_dir = root.join("cache");
            settings.build_root = root.join("build");
            settings.out_dir = root.join("out");
            Self { root, settings }
        }

        fn write(&self, file: &str, text: &str) -> PathBuf {
            let path = self.root.join("test/foo").join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        fn check(&self) -> Result<(), String> {
            check(&self.root, "test/foo", &self.settings)
        }

        fn plan(&self) -> String {
            plan(&self.root, "foo", &self.settings).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn matrix_verifies_distinct_caches_and_platform_sources_separately() {
        let mut f = Fixture::new("matrix-cache");
        f.write(
            "build.toml",
            r#"
[versions]
list=["1"]
[[build]]
version="*"
source=["https://example.invalid/$ARCH"]
"#,
        );
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        f.write("metadata.toml", &format!(
            "[files.amd64]\nsize=3\nhashes.sha256='{hash}'\n[files.arm64]\nsize=3\nhashes.sha256='{hash}'"
        ));
        let data = f.write("distfiles/amd64", "abc");
        f.settings.offline = true;
        f.settings.distfiles = Some(data.parent().unwrap().into());
        let mut arm = f.settings.clone();
        arm.arch = "arm64".into();
        let mut elsewhere = f.settings.clone();
        elsewhere.distfiles = Some(f.root.join("empty"));
        let mut legacy = elsewhere.clone();
        legacy.cache_dir = f
            .write("cache/distfiles/amd64", "abc")
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .into();
        let matrix = [
            f.settings.clone(),
            arm,
            elsewhere,
            legacy,
            f.settings.clone(),
        ];
        let run = || check_many(&f.root, Some("test/foo"), &matrix, false).unwrap();
        let results = run();
        assert_eq!(
            results
                .iter()
                .map(|r| r.error.is_none())
                .collect::<Vec<_>>(),
            [true, false, false, true, true]
        );
        fs::write(&data, "xyz").unwrap();
        assert!(run()[0].error.as_ref().unwrap().contains("sha256 mismatch"));
    }

    #[test]
    fn preview_uses_selected_conditionals_and_patch_order_without_writing() {
        let f = Fixture::new("preview");
        f.write(
            "build.toml",
            r#"
[versions]
list = ["1", "2"]
[[build]]
version = "1"
engine = "autoconf"
[[build]]
version = "*"
engine = "make"
env = ["A=$PV", "B=$A-$ARCH"]
source = ["ARCH:amd64?https://example.invalid/${P}.tar.gz -> foo.tar.gz", "ARCH:386?unused"]
patches = ["ARCH:amd64?gcc*/f?.patch", "PV:1?missing.patch"]
options = ["keep_la_files", "ARCH:386?unknown"]
import = ["sys-libs/zlib"]
compile_pre = "exit 1"
compile_args = ["FLAG=$B"]
install_args = ["-j", "2"]
"#,
        );
        for patch in ["gcc10/f3.patch", "gcc2/f1.patch", "gcc2/f12.patch"] {
            f.write(&format!("files/{patch}"), "");
        }
        f.check().unwrap();
        let preview = f.plan();
        for text in [
            "Version  2",
            "Engine   make",
            "Options  keep_la_files",
            "https://example.invalid/foo-2.tar.gz -> foo.tar.gz",
            "files/gcc2/f1.patch\nPatch    files/gcc10/f3.patch",
            "Import   sys-libs/zlib",
            "B=2-amd64",
            "hook  exit 1",
            "[${S}] make -j2 FLAG=2-amd64",
            "make install DESTDIR=/build/foo-2/dist -j 2",
        ] {
            assert!(preview.contains(text), "missing {text} in {preview}");
        }
        assert!(!preview.contains("f12.patch"));
        assert!(!preview.contains("unused"));
        assert!(!f.root.join("test/foo/metadata.toml").exists());
        for dir in ["cache", "build", "out"] {
            assert!(!f.root.join(dir).exists());
        }
    }

    #[test]
    fn check_reports_invalid_selection_sources_and_rules() {
        let mut f = Fixture::new("errors");
        f.settings.version = Some("2".into());
        f.write("build.toml", "[[build]]\nversion='1'");
        assert!(f.check().unwrap_err().contains("no build rule"));
        for (rule, expected) in [
            ("engine='unknown'", "unsupported engine"),
            ("engine='make'\nscript='false'", "script requires"),
            ("engine='auto'\nscript='true'", "script requires"),
            ("post_load='false'", "post_load requires"),
            ("engine='python'\ncompile_args=['x']", "compile_args"),
            ("engine='perl'\ninstall_args=['x']", "install_args"),
            ("engine='waf'\noptions=['no_install']", "no_install"),
            ("engine='none'\narguments=['x']", "arguments"),
            (
                "engine='make'\noptions=['light']",
                "requires engine autoconf",
            ),
            (
                "engine='meson'\noptions=['no_install']\ninstall_args=['x']",
                "install_args",
            ),
            ("options=['typo']", "unsupported option"),
            ("env=['invalid']", "invalid env"),
            ("env=['S=/tmp']", "cannot detect engine"),
            ("env=['S=/builder']", "cannot detect engine"),
            ("patches=['missing.patch']", "missing patch"),
            ("patches=['gcc*/f?.patch']", "no patch matches"),
            (
                "source=['git+https://example.invalid']",
                "expected git+URL#ref",
            ),
            ("source=['pypi:']", "empty PyPI"),
            ("source=['https://example.invalid/']", "invalid source file"),
            ("source=['invalid']", "invalid source URL"),
        ] {
            f.write("build.toml", &format!("[[build]]\nversion='*'\n{rule}"));
            let err = f.check().unwrap_err();
            assert!(err.contains(expected), "{rule}: {err}");
        }
        // An explicit engine can work in a directory only the guest sees.
        f.write(
            "build.toml",
            "[[build]]\nversion='*'\nengine='make'\nenv=['S=/tmp']",
        );
        f.check().unwrap();
    }

    #[test]
    fn yaml_timestamp_comes_from_the_selected_file() {
        let f = Fixture::new("yaml");
        let path = f.write(
            "build.yaml",
            "versions:\n  list: ['1']\nbuild:\n  - version: '*'\n    engine: none\n",
        );
        fs::File::open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(12345))
            .unwrap();
        let preview = f.plan();
        assert!(preview.contains("build.yaml"));
        assert!(preview.contains("SOURCE_DATE_EPOCH=12345"));
    }

    #[test]
    fn dynamic_inputs_are_deferred() {
        let mut f = Fixture::new("dynamic");
        f.write(
            "build.toml",
            r#"
[versions]
list = ["1"]
[[build]]
version = "*"
source = ["pypi", "git+https://example.invalid/repo#v1"]
source_script = ["exit 1"]
"#,
        );
        let preview = f.plan();
        assert!(preview.contains("Source script (deferred)  exit 1"));
        assert!(preview.contains("Detect engine"));
        f.write("foo-1.sh", "exit 1\n");
        f.settings.prefer_script = true;
        let script = f.plan();
        assert!(script.contains("foo-1.sh"));
        assert!(!script.contains("build.toml"));
    }
}
