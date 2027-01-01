//! Inspect the selected recipe without running a guest, evaluating scripts,
//! fetching sources or changing the checkout.
mod matrix;
pub use matrix::{CheckResult, Selection, Source, check_many};

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use crate::Settings;
use crate::build::{Definition, Inputs, apply_env, split_source};
use crate::plan::{Layout, PHASES, Step};
use crate::recipe::{Package, Script};
use crate::util::{expand, shell_quote};

/// Validate the selected recipe and version using local files only.
///
/// For scripts this checks selection and readability. For declarative recipes
/// it also checks the matching build rule, metadata, options, environment,
/// static sources and patch files after evaluating conditionals. Runtime
/// effects of extraction, imports, scripts and hooks are outside this check.
///
/// # Errors
/// The target or selected recipe is invalid.
pub fn check(repo: &Path, name: &str, settings: &Settings) -> Result<(), String> {
    let pkg = Package::find(repo, name)?;
    settings.target()?;
    if !settings.prefer_script && pkg.has_config() {
        Inputs::read(&pkg)?.resolve(&pkg, settings, true)?;
    } else {
        check_script(
            &pkg.select_script(settings.version.as_deref(), settings.prefer_script)?,
            settings,
        )?;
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

/// Check a recipe and return a human-readable preview of the selected build.
/// Variable expansions use values known before the guest starts.
///
/// # Errors
/// As for [`check`].
pub fn plan(repo: &Path, name: &str, settings: &Settings) -> Result<String, String> {
    let pkg = Package::find(repo, name)?;
    let target = settings.target()?;
    let mut lines = vec![
        format!("Package  {}", pkg.full_name),
        format!("Target   {}", target.platform),
        format!("Root     {}", root_name(settings)),
    ];
    for path in &settings.unsigned {
        lines.push(format!("Unsigned {}", path.display()));
    }
    for tool in &settings.bootstrap_packages {
        lines.push(format!("Extra tool  {tool}"));
    }
    if !settings.prefer_script && pkg.has_config() {
        let def = Inputs::read(&pkg)?.resolve(&pkg, settings, false)?;
        lines.push(format!(
            "Version  {} (rule {})",
            def.vars["PV"], def.i.version
        ));
        lines.push(format!("Recipe   {}", pkg.dir.join(def.file).display()));
        describe(&def, &mut lines)?;
    } else {
        let script = pkg.select_script(settings.version.as_deref(), settings.prefer_script)?;
        check_script(&script, settings)?;
        lines.push(format!("Version  {}", script.version));
        lines.push(format!("Script   {}", script.path.display()));
        lines.push(format!("SOURCE_DATE_EPOCH={}", pkg.epoch_of(&script.path)));
        lines.push("The script determines sources and commands at build time.".into());
    }
    Ok(lines.join("\n"))
}

fn describe(def: &Definition, lines: &mut Vec<String>) -> Result<(), String> {
    let i = &def.i;
    lines.push(format!("Engine   {}", i.engine));
    if !i.outputs.is_empty() {
        lines.push(format!("Outputs  {}", i.outputs.join(" ")));
    }
    if !i.options.is_empty() {
        lines.push(format!("Options  {}", i.options.join(" ")));
    }
    let mut vars = def.vars.clone();
    apply_env(&mut vars, &i.env);
    let mut known_dir = i.source_script.is_empty();
    for source in &i.source {
        let source = expand(source, &vars);
        known_dir &= i.has_option("no_extract") && !source.starts_with("git+");
        let note = if source.starts_with("git+") {
            "git checkout".to_string()
        } else if source == "pypi" || source.starts_with("pypi:") {
            "PyPI source distribution".into()
        } else {
            let (_, name) = split_source(&source);
            match def.meta.files.get(&name) {
                Some(f) => format!("{name}, {} bytes, {} hashes", f.size, f.hashes.len()),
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

    // S normally comes from extraction. Keep its name visible in commands
    // instead of pretending to know the layout of an unexamined archive.
    let src = vars
        .get("S")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| {
            if known_dir {
                def.vars["WORKDIR"].clone()
            } else {
                "${S}".to_string()
            }
        });
    vars.clone_from(&def.vars);
    vars.insert("S".into(), src.clone());
    apply_env(&mut vars, &i.env);
    lines
        .push("\nInitial variables (extraction, imports and hook exports can change these)".into());
    for (k, value) in vars.iter().collect::<BTreeMap<_, _>>() {
        lines.push(format!("  {k}={}", shell_quote(value)));
    }

    let dir = vars
        .get("S")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or(src);
    describe_steps(def, &dir, vars, lines)
}

fn describe_steps(
    def: &Definition,
    src: &str,
    mut vars: HashMap<String, String>,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    let i = &def.i;
    lines.push("\nBuild steps using initial values".into());
    for (field, values) in [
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
    } else {
        for phase in PHASES {
            let layout = Layout {
                i,
                vars: &vars,
                prefix: format!("/pkg/main/{}", def.vars["PKG"]),
                pvrf: &def.vars["PVRF"],
                src,
                temp: &def.vars["T"],
                dist: &def.vars["D"],
                base: &def.base,
                chost: &def.vars["CHOST"],
                libsuffix: &def.vars["LIBSUFFIX"],
                ncpus: def.ncpus,
            };
            for step in layout.phase(&i.engine, phase)? {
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
                        vars.insert(key, value);
                    }
                    Step::Write { path, .. } => lines.push(format!("  write {path}")),
                    Step::Gnuconfig => lines.push("  Update config.sub and config.guess".into()),
                }
            }
        }
    }
    if i.engine == "auto" {
        lines.push("  Finalization depends on the detected engine.".into());
    } else if i.engine != "python" {
        if !i.has_option("no_fixelf") {
            lines.push("  fixelf".into());
        }
        if !i.has_option("no_organize") {
            lines.push("  organize".into());
        }
    }
    lines.push("  archive".into());
    if i.archive_load && !i.post_load.is_empty() {
        lines.push("  load archive".into());
        for hook in &i.post_load {
            lines.push(format!("  post_load  {hook}"));
        }
        lines.push("  archive".into());
    }
    Ok(())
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
