//! What a `build.toml` engine does, as a list of [`Step`]s: worked out from
//! the recipe and the build's layout alone, without the sandbox, so the
//! command lines can be checked by tests. `BuildEnv` runs them.

use std::collections::HashMap;

use crate::recipe::Instructions;
use crate::util::{expand, shell_quote};

/// Engines `build.toml` knows.
pub const ENGINES: &[&str] = &[
    "autoconf", "cmake", "meson", "make", "python", "perl", "waf", "none",
];

/// One thing a build does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Run a command in a directory.
    Run { dir: String, argv: Vec<String> },
    /// Run shell snippets in a directory, each in its own bash, with the
    /// `common/init.sh` helpers loaded; what they export stays set.
    Hooks { dir: String, scripts: Vec<String> },
    /// Set a build variable.
    Set { key: String, value: String },
    /// Write a file (a guest path in the build directory).
    Write { path: String, text: String },
    /// Replace the `config.sub`/`config.guess` under `$WORKDIR` with
    /// current ones.
    Gnuconfig,
}

/// A build's directories, variables and recipe: what the plan depends on.
pub struct Layout<'a> {
    pub i: &'a Instructions,
    pub vars: &'a HashMap<String, String>,
    /// `/pkg/main/{category}.{name}`.
    pub prefix: String,
    pub pvrf: &'a str,
    pub src: &'a str,
    pub temp: &'a str,
    pub dist: &'a str,
    pub base: &'a str,
    pub chost: &'a str,
    pub libsuffix: &'a str,
    pub ncpus: usize,
}

fn hooks(dir: &str, scripts: &[String]) -> Option<Step> {
    (!scripts.is_empty()).then(|| Step::Hooks {
        dir: dir.to_string(),
        scripts: scripts.to_vec(),
    })
}

fn run(dir: &str, argv: Vec<String>) -> Step {
    Step::Run {
        dir: dir.to_string(),
        argv,
    }
}

/// An option's value (e.g. the "2" of "-j 2") isn't an install target.
/// Make's jobs and load options take *optional* numeric operands.
fn has_target(tool: &str, args: &[String]) -> bool {
    let mut words = args.iter().map(String::as_str).peekable();
    while let Some(word) = words.next() {
        if word == "--" {
            return words.any(|w| !w.contains('='));
        }
        if !word.starts_with('-') && !word.contains('=') {
            return true;
        }
        let operand = if tool == "ninja" {
            matches!(word, "-C" | "-d" | "-f" | "-j" | "-k" | "-l" | "-t" | "-w")
        } else {
            match word {
                "-j" | "--jobs" => words.peek().is_some_and(|v| v.parse::<usize>().is_ok()),
                "-l" | "--load-average" | "--max-load" => {
                    words.peek().is_some_and(|v| v.parse::<f64>().is_ok())
                }
                "-C" | "--directory" | "-E" | "--eval" | "-f" | "--file" | "--makefile" | "-I"
                | "--include-dir" | "-o" | "--old-file" | "--assume-old" | "-W" | "--what-if"
                | "--new-file" | "--assume-new" => true,
                _ => false,
            }
        };
        if operand {
            words.next();
        }
    }
    false
}

impl Layout<'_> {
    /// `/pkg/main/{category}.{name}.{kind}.{pvrf}`.
    pub fn dir(&self, kind: &str) -> String {
        format!("{}.{kind}.{}", self.prefix, self.pvrf)
    }

    fn var(&self, k: &str) -> &str {
        self.vars.get(k).map_or("", String::as_str)
    }

    fn expanded(&self, args: &[String]) -> Vec<String> {
        args.iter().map(|a| expand(a, self.vars)).collect()
    }

    fn has(&self, opt: &str) -> bool {
        self.i.has_option(opt)
    }

    /// `-jN`, unless the `serial` option is set.
    fn jobs(&self) -> Vec<String> {
        if self.has("serial") {
            vec![]
        } else {
            vec![format!("-j{}", self.ncpus)]
        }
    }

    /// `tool [-jN] <args> <compile_args>`.
    fn compile_cmd(&self, tool: &str, args: &[String]) -> Vec<String> {
        let mut argv = vec![tool.to_string()];
        argv.extend(self.jobs());
        argv.extend(args.iter().cloned());
        argv.extend(self.expanded(&self.i.compile_args));
        argv
    }

    /// `tool install <fixed> <install_args>`; targets in `install_args`
    /// replace `install`.
    fn install_cmd(&self, tool: &str, fixed: &[String]) -> Vec<String> {
        let extra = self.expanded(&self.i.install_args);
        let mut argv = vec![tool.to_string()];
        if !has_target(tool, &extra) {
            argv.push("install".into());
        }
        argv.extend(fixed.iter().cloned());
        argv.extend(extra);
        argv
    }

    /// The engine's steps, `prepare` hooks excluded.
    pub fn steps(&self, engine: &str) -> Result<Vec<Step>, String> {
        Ok(match engine {
            "autoconf" => self.autoconf(),
            "cmake" => self.cmake(),
            "meson" => self.meson(),
            "make" => self.make(),
            "python" => self.helper("inherit python\npythonsetup"),
            "perl" => self.helper("inherit perl\nperlsetup"),
            "waf" => self.helper("inherit waf\ndowaf"),
            "none" => self.none(),
            e => {
                return Err(format!(
                    "unsupported engine: {e} (known: {})",
                    ENGINES.join(", ")
                ));
            }
        })
    }

    /// The configure command line of the autoconf engine.
    pub fn configure_args(&self) -> Vec<String> {
        let cnf = match self.var("CONFPATH") {
            "" => format!("{}/configure", self.src),
            p => p.to_string(),
        };
        let mut args = vec![cnf, format!("--prefix={}", self.dir("core"))];
        if !self.has("light") {
            args.push("--sysconfdir=/etc".into());
            if !self.has("213") {
                args.push("--localstatedir=/var".into());
            }
            args.extend([
                format!("--host={}", self.chost),
                format!("--build={}", self.chost),
                format!("--includedir={}/include", self.dir("dev")),
                format!("--libdir={}/lib{}", self.dir("libs"), self.libsuffix),
                format!("--datarootdir={}/share", self.dir("core")),
                format!("--mandir={}/man", self.dir("doc")),
            ]);
            if !self.has("213") {
                args.push(format!("--docdir={}/doc", self.dir("doc")));
            }
        }
        args.extend(self.expanded(&self.i.arguments));
        args
    }

    fn autoconf(&self) -> Vec<Step> {
        let i = self.i;
        let configure = self.configure_args();
        let cnf_dir = configure[0]
            .rsplit_once('/')
            .map_or("/", |p| p.0)
            .to_string();
        let build_dir = if self.has("build_in_tree") {
            cnf_dir.clone()
        } else {
            self.temp.to_string()
        };
        let mut steps = vec![Step::Gnuconfig];
        steps.extend(hooks(self.src, &i.configure_pre));
        if self.has("autoreconf") {
            steps.extend(hooks(self.src, &["aautoreconf".to_string()]));
        }
        steps.push(run(&build_dir, configure));
        steps.extend(hooks(&cnf_dir, &i.configure_post));
        steps.extend(hooks(&build_dir, &i.compile_pre));
        steps.push(run(&build_dir, self.compile_cmd("make", &[])));
        steps.extend(hooks(&build_dir, &i.compile_post));
        steps.extend(hooks(&build_dir, &i.install_pre));
        if !self.has("no_install") {
            let fixed = [
                format!("DESTDIR={}", self.dist),
                "LDCONFIG=/bin/true".into(),
            ];
            steps.push(run(&build_dir, self.install_cmd("make", &fixed)));
        }
        steps.extend(hooks(&build_dir, &i.install_post));
        steps
    }

    /// The files the cmake engine writes: (rules, common config).
    pub fn cmake_files(&self) -> [(String, String); 2] {
        let rules = format!("{}/azusa_rules.cmake", self.base);
        let cpp = self.var("CPPFLAGS");
        let fc = self.var("FCFLAGS");
        let rules_text = format!(
            "set(CMAKE_ASM_COMPILE_OBJECT \"<CMAKE_ASM_COMPILER> <DEFINES> <INCLUDES> {cpp} <FLAGS> -o <OBJECT> -c <SOURCE>\" CACHE STRING \"ASM compile command\" FORCE)\n\
set(CMAKE_ASM-ATT_COMPILE_OBJECT \"<CMAKE_ASM-ATT_COMPILER> <DEFINES> <INCLUDES> {cpp} <FLAGS> -o <OBJECT> -c -x assembler <SOURCE>\" CACHE STRING \"ASM-ATT compile command\" FORCE)\n\
set(CMAKE_ASM-ATT_LINK_FLAGS \"-nostdlib\" CACHE STRING \"ASM-ATT link flags\" FORCE)\n\
set(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> <DEFINES> <INCLUDES> {cpp} <FLAGS> -o <OBJECT> -c <SOURCE>\" CACHE STRING \"C compile command\" FORCE)\n\
set(CMAKE_CXX_COMPILE_OBJECT \"<CMAKE_CXX_COMPILER> <DEFINES> <INCLUDES> {cpp} <FLAGS> -o <OBJECT> -c <SOURCE>\" CACHE STRING \"C++ compile command\" FORCE)\n\
set(CMAKE_Fortran_COMPILE_OBJECT \"<CMAKE_Fortran_COMPILER> <DEFINES> <INCLUDES> {fc} <FLAGS> -o <OBJECT> -c <SOURCE>\" CACHE STRING \"Fortran compile command\" FORCE)\n"
        );
        let common = format!("{}/azusa_common_config.cmake", self.base);
        let (core, libs, doc, sfx) = (
            self.dir("core"),
            self.dir("libs"),
            self.dir("doc"),
            self.libsuffix,
        );
        let common_text = format!(
            "set(LIB_SUFFIX \"{sfx}\" CACHE STRING \"library path suffix\" FORCE)\n\
set(CMAKE_INSTALL_BINDIR \"{core}/bin\" CACHE PATH \"\")\n\
set(CMAKE_INSTALL_DATADIR \"{core}/share\" CACHE PATH \"\")\n\
set(CMAKE_INSTALL_LIBDIR \"{libs}/lib{sfx}\" CACHE PATH \"Output directory for libraries\")\n\
set(CMAKE_INSTALL_DOCDIR \"{doc}\" CACHE PATH \"\")\n\
set(CMAKE_INSTALL_INFODIR \"{doc}/info\" CACHE PATH \"\")\n\
set(CMAKE_INSTALL_MANDIR \"{doc}/man\" CACHE PATH \"\")\n\
set(CMAKE_USER_MAKE_RULES_OVERRIDE \"{rules}\" CACHE FILEPATH \"Azusa override rules\")\n\
set(BUILD_SHARED_LIBS ON CACHE BOOL \"\")\n"
        );
        [(rules, rules_text), (common, common_text)]
    }

    /// The cmake command line.
    pub fn cmake_args(&self) -> Vec<String> {
        let root = match self.var("CMAKE_ROOT") {
            "" => self.src,
            v => v,
        };
        let cflags = format!("{} -O2", self.var("CPPFLAGS")).trim().to_string();
        let mut args = vec![
            "cmake".to_string(),
            root.to_string(),
            "-C".into(),
            format!("{}/azusa_common_config.cmake", self.base),
            "-G".into(),
            "Ninja".into(),
            "-Wno-dev".into(),
            format!("-DCMAKE_INSTALL_PREFIX={}", self.dir("core")),
            "-DCMAKE_BUILD_TYPE=Release".into(),
            "-DBUILD_SHARED_LIBS=ON".into(),
            format!(
                "-DCMAKE_SYSTEM_INCLUDE_PATH={}",
                self.var("CMAKE_SYSTEM_INCLUDE_PATH")
            ),
            format!(
                "-DCMAKE_SYSTEM_LIBRARY_PATH={}",
                self.var("CMAKE_SYSTEM_LIBRARY_PATH")
            ),
            format!("-DCMAKE_C_FLAGS={cflags}"),
            format!("-DCMAKE_CXX_FLAGS={cflags}"),
        ];
        args.extend(self.expanded(&self.i.arguments));
        args
    }

    fn cmake(&self) -> Vec<Step> {
        let mut steps: Vec<Step> = self
            .cmake_files()
            .into_iter()
            .map(|(path, text)| Step::Write { path, text })
            .collect();
        // for kde's extra-cmake-modules
        steps.push(Step::Set {
            key: "ECM_DIR".into(),
            value: "/pkg/main/kde-frameworks.extra-cmake-modules.core/share/ECM/cmake".into(),
        });
        steps.extend(self.ninja_build(self.cmake_args()));
        steps
    }

    /// The meson command line.
    pub fn meson_args(&self) -> Vec<String> {
        let root = match self.var("MESON_ROOT") {
            "" => self.src,
            v => v,
        };
        let mut args = vec![
            "meson".to_string(),
            "setup".into(),
            root.to_string(),
            format!("--prefix={}", self.dir("core")),
            format!("--libdir={}/lib{}", self.dir("libs"), self.libsuffix),
            format!("--includedir={}/include", self.dir("dev")),
            format!("--mandir={}/man", self.dir("doc")),
            "-Dbuildtype=release".into(),
        ];
        args.extend(self.expanded(&self.i.arguments));
        args
    }

    fn meson(&self) -> Vec<Step> {
        self.ninja_build(self.meson_args())
    }

    /// Configure with `configure` in `$T`, then ninja and ninja install.
    fn ninja_build(&self, configure: Vec<String>) -> Vec<Step> {
        let (i, dir) = (self.i, self.temp);
        let mut steps = Vec::new();
        steps.extend(hooks(dir, &i.configure_pre));
        steps.push(run(dir, configure));
        steps.extend(hooks(dir, &i.configure_post));
        steps.extend(hooks(dir, &i.compile_pre));
        steps.push(run(dir, self.compile_cmd("ninja", &[])));
        steps.extend(hooks(dir, &i.compile_post));
        steps.push(Step::Set {
            key: "DESTDIR".into(),
            value: self.dist.to_string(),
        });
        steps.extend(hooks(dir, &i.install_pre));
        if !self.has("no_install") {
            steps.push(run(dir, self.install_cmd("ninja", &[])));
        }
        steps.extend(hooks(dir, &i.install_post));
        steps
    }

    /// Plain make in `$S`: `arguments` go to both make and make install.
    fn make(&self) -> Vec<Step> {
        let (i, dir) = (self.i, self.src);
        let args = self.expanded(&i.arguments);
        let mut steps = Vec::new();
        steps.extend(hooks(dir, &i.configure_pre));
        steps.extend(hooks(dir, &i.configure_post));
        steps.extend(hooks(dir, &i.compile_pre));
        steps.push(run(dir, self.compile_cmd("make", &args)));
        steps.extend(hooks(dir, &i.compile_post));
        steps.extend(hooks(dir, &i.install_pre));
        if !self.has("no_install") {
            let mut fixed = vec![format!("DESTDIR={}", self.dist)];
            fixed.extend(args);
            steps.push(run(dir, self.install_cmd("make", &fixed)));
        }
        steps.extend(hooks(dir, &i.install_post));
        steps
    }

    /// One `common/` helper doing configure, compile and install, called in
    /// `$S` with `arguments`; the `_pre` hooks run before it, the `_post`
    /// ones after.
    fn helper(&self, call: &str) -> Vec<Step> {
        let (i, dir) = (self.i, self.src);
        let mut script = call.to_string();
        for a in self.expanded(&i.arguments) {
            script.push(' ');
            script.push_str(&shell_quote(&a));
        }
        let mut steps = Vec::new();
        for h in [&i.configure_pre, &i.compile_pre, &i.install_pre] {
            steps.extend(hooks(dir, h));
        }
        steps.extend(hooks(dir, &[script]));
        for h in [&i.configure_post, &i.compile_post, &i.install_post] {
            steps.extend(hooks(dir, h));
        }
        steps
    }

    /// No build commands: the hooks and `script`, in `$S`.
    fn none(&self) -> Vec<Step> {
        let i = self.i;
        [
            &i.configure_pre,
            &i.configure_post,
            &i.compile_pre,
            &i.script,
            &i.compile_post,
            &i.install_pre,
            &i.install_post,
        ]
        .into_iter()
        .filter_map(|h| hooks(self.src, h))
        .collect()
    }
}

/// The engine for a source tree, from the files at its top (`exists` tells
/// whether one is there), with the options it implies.
pub fn detect_engine(
    exists: impl Fn(&str) -> bool,
) -> Option<(&'static str, &'static [&'static str])> {
    const RULES: &[(&[&str], &str, &[&str])] = &[
        (&["CMakeLists.txt"], "cmake", &[]),
        (&["meson.build", "meson_options.txt"], "meson", &[]),
        (&["configure"], "autoconf", &[]),
        (
            &["configure.ac", "configure.in"],
            "autoconf",
            &["autoreconf"],
        ),
        (&["wscript"], "waf", &[]),
        (&["Makefile.PL", "Build.PL"], "perl", &[]),
        (&["pyproject.toml", "setup.py"], "python", &[]),
        (&["Makefile", "GNUmakefile", "makefile"], "make", &[]),
    ];
    RULES
        .iter()
        .find(|(files, _, _)| files.iter().any(|f| exists(f)))
        .map(|(_, e, o)| (*e, *o))
}

/// What runs a hook: bash, with `common/init.sh` sourced for its helpers
/// (`apatch`, `importpkg`, `dobin`, `inherit`, …) and variables, minus what
/// it does when a script starts (clearing and entering the build
/// directory): `rm`, `mkdir` and `cd` are disabled while it loads. The
/// environment is put back as it was afterwards, so the build's variables
/// win over init.sh's. `$0` must be `{PN}-{PV}.sh`, as init.sh derives the
/// version from it. `set -eo pipefail` stays on, as in scripts.
pub const HOOK_PRELUDE: &str = r#"__apkg_env="$(export -p)"
__apkg_cwd="$PWD"
builtin cd "$BASEDIR" || exit 1
rm() { :; }
mkdir() { :; }
cd() { :; }
source "$ROOTDIR/common/init.sh"
unset -f rm mkdir cd
eval "$__apkg_env"
builtin cd "$__apkg_cwd" || exit 1
unset __apkg_env __apkg_cwd
"#;

/// The bash script running `body` as a hook: the prelude, then `body`;
/// when it succeeds, its environment is written to `env_out` (NUL
/// separated, as `env -0` prints it).
pub fn hook_script(body: &str, env_out: &str) -> String {
    format!(
        "{HOOK_PRELUDE}trap '__apkg_rc=$?; if [ $__apkg_rc -eq 0 ]; then env -0 >{}; fi; exit $__apkg_rc' EXIT\n{body}\n",
        shell_quote(env_out)
    )
}

/// Variables a hook's environment has that aren't the build's.
const HOOK_ONLY_VARS: &[&str] = &["PWD", "OLDPWD", "SHLVL", "_", "HOME", "HOSTNAME"];

/// Apply the environment a hook left (`env -0` output) to `vars`: what it
/// set or changed is set, what it unset is removed.
pub fn apply_hook_env(vars: &mut HashMap<String, String>, env0: &[u8]) {
    let text = String::from_utf8_lossy(env0);
    let mut seen: HashMap<String, String> = HashMap::new();
    for kv in text.split('\0') {
        let Some((k, v)) = kv.split_once('=') else {
            continue;
        };
        if k.is_empty()
            || HOOK_ONLY_VARS.contains(&k)
            || k.starts_with("BASH_FUNC_")
            || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            continue;
        }
        seen.insert(k.to_string(), v.to_string());
    }
    vars.retain(|k, _| seen.contains_key(k));
    vars.extend(seen);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars() -> HashMap<String, String> {
        [
            ("CPPFLAGS", "-pipe -Wall"),
            ("PN", "foo"),
            ("PV", "1.0"),
            ("D", "/build/foo-1.0/dist"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
    }

    fn layout<'a>(i: &'a Instructions, vars: &'a HashMap<String, String>) -> Layout<'a> {
        Layout {
            i,
            vars,
            prefix: "/pkg/main/cat.foo".into(),
            pvrf: "1.0.linux.amd64",
            src: "/build/foo-1.0/work/foo-1.0",
            temp: "/build/foo-1.0/temp",
            dist: "/build/foo-1.0/dist",
            base: "/build/foo-1.0",
            chost: "x86_64-pc-linux-gnu",
            libsuffix: "64",
            ncpus: 4,
        }
    }

    fn argvs(steps: &[Step]) -> Vec<String> {
        steps
            .iter()
            .map(|s| match s {
                Step::Run { dir, argv } => format!("{dir}: {}", argv.join(" ")),
                Step::Hooks { dir, scripts } => format!("{dir}: hooks {}", scripts.join(" | ")),
                Step::Set { key, value } => format!("set {key}={value}"),
                Step::Write { path, .. } => format!("write {path}"),
                Step::Gnuconfig => "gnuconfig".into(),
            })
            .collect()
    }

    #[test]
    fn autoconf() {
        let i = Instructions {
            options: vec!["autoreconf".into()],
            arguments: vec!["--with-x=${PN}".into()],
            configure_pre: vec!["sed -i s/a/b/ configure.ac".into()],
            compile_args: vec!["V=1".into()],
            install_args: vec!["install-strip".into()],
            install_post: vec!["dodoc README".into()],
            ..Instructions::default()
        };
        let v = vars();
        let steps = layout(&i, &v).steps("autoconf").unwrap();
        let s = "/build/foo-1.0/work/foo-1.0";
        let t = "/build/foo-1.0/temp";
        assert_eq!(
            argvs(&steps),
            [
                "gnuconfig".to_string(),
                format!("{s}: hooks sed -i s/a/b/ configure.ac"),
                format!("{s}: hooks aautoreconf"),
                format!(
                    "{t}: {s}/configure --prefix=/pkg/main/cat.foo.core.1.0.linux.amd64 \
--sysconfdir=/etc --localstatedir=/var --host=x86_64-pc-linux-gnu --build=x86_64-pc-linux-gnu \
--includedir=/pkg/main/cat.foo.dev.1.0.linux.amd64/include \
--libdir=/pkg/main/cat.foo.libs.1.0.linux.amd64/lib64 \
--datarootdir=/pkg/main/cat.foo.core.1.0.linux.amd64/share \
--mandir=/pkg/main/cat.foo.doc.1.0.linux.amd64/man \
--docdir=/pkg/main/cat.foo.doc.1.0.linux.amd64/doc --with-x=foo"
                ),
                format!("{t}: make -j4 V=1"),
                format!("{t}: make DESTDIR=/build/foo-1.0/dist LDCONFIG=/bin/true install-strip"),
                format!("{t}: hooks dodoc README"),
            ]
        );
    }

    #[test]
    fn autoconf_light_in_tree_with_confpath() {
        let i = Instructions {
            options: vec!["light".into(), "build_in_tree".into(), "serial".into()],
            ..Instructions::default()
        };
        let mut v = vars();
        v.insert(
            "CONFPATH".into(),
            "/build/foo-1.0/work/foo-1.0/unix/configure".into(),
        );
        let steps = layout(&i, &v).steps("autoconf").unwrap();
        let u = "/build/foo-1.0/work/foo-1.0/unix";
        assert_eq!(
            argvs(&steps)[1..],
            [
                format!("{u}: {u}/configure --prefix=/pkg/main/cat.foo.core.1.0.linux.amd64"),
                format!("{u}: make"),
                format!("{u}: make install DESTDIR=/build/foo-1.0/dist LDCONFIG=/bin/true"),
            ]
        );
    }

    #[test]
    fn autoconf_213_has_no_docdir_nor_localstatedir() {
        let i = Instructions {
            options: vec!["213".into()],
            ..Instructions::default()
        };
        let v = vars();
        let args = layout(&i, &v).configure_args();
        assert!(!args.iter().any(|a| a.starts_with("--docdir")));
        assert!(!args.iter().any(|a| a.starts_with("--localstatedir")));
        assert!(args.contains(&"--sysconfdir=/etc".to_string()));
    }

    #[test]
    fn cmake() {
        let i = Instructions {
            arguments: vec!["-DFOO=ON".into()],
            compile_args: vec!["mytarget".into()],
            options: vec!["no_install".into()],
            install_post: vec!["dobin mytarget".into()],
            ..Instructions::default()
        };
        let v = vars();
        let l = layout(&i, &v);
        let steps = l.steps("cmake").unwrap();
        let t = "/build/foo-1.0/temp";
        assert_eq!(
            argvs(&steps),
            [
                "write /build/foo-1.0/azusa_rules.cmake".to_string(),
                "write /build/foo-1.0/azusa_common_config.cmake".into(),
                "set ECM_DIR=/pkg/main/kde-frameworks.extra-cmake-modules.core/share/ECM/cmake"
                    .into(),
                format!(
                    "{t}: cmake /build/foo-1.0/work/foo-1.0 -C /build/foo-1.0/azusa_common_config.cmake \
-G Ninja -Wno-dev -DCMAKE_INSTALL_PREFIX=/pkg/main/cat.foo.core.1.0.linux.amd64 \
-DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=ON -DCMAKE_SYSTEM_INCLUDE_PATH= \
-DCMAKE_SYSTEM_LIBRARY_PATH= -DCMAKE_C_FLAGS=-pipe -Wall -O2 -DCMAKE_CXX_FLAGS=-pipe -Wall -O2 -DFOO=ON"
                ),
                format!("{t}: ninja -j4 mytarget"),
                "set DESTDIR=/build/foo-1.0/dist".into(),
                format!("{t}: hooks dobin mytarget"),
            ]
        );
        let common = &l.cmake_files()[1].1;
        assert!(
            common
                .contains("CMAKE_INSTALL_LIBDIR \"/pkg/main/cat.foo.libs.1.0.linux.amd64/lib64\"")
        );
    }

    #[test]
    fn meson_root() {
        let i = Instructions {
            arguments: vec!["-Ddocs=disabled".into()],
            ..Instructions::default()
        };
        let mut v = vars();
        v.insert("MESON_ROOT".into(), "/src/sub".into());
        let args = layout(&i, &v).meson_args();
        assert_eq!(args[..3], ["meson", "setup", "/src/sub"]);
        assert_eq!(args.last().unwrap(), "-Ddocs=disabled");
    }

    #[test]
    fn make() {
        let i = Instructions {
            arguments: vec!["PREFIX=/pkg/main/${PN}".into()],
            compile_args: vec!["lib".into()],
            ..Instructions::default()
        };
        let v = vars();
        let steps = layout(&i, &v).steps("make").unwrap();
        let s = "/build/foo-1.0/work/foo-1.0";
        assert_eq!(
            argvs(&steps),
            [
                format!("{s}: make -j4 PREFIX=/pkg/main/foo lib"),
                format!("{s}: make install DESTDIR=/build/foo-1.0/dist PREFIX=/pkg/main/foo"),
            ]
        );
    }

    #[test]
    fn install_targets_and_option_values() {
        for (tool, args, target) in [
            ("make", vec!["-j", "2"], false),
            ("make", vec!["--jobs", "4", "-C", "subdir"], false),
            ("make", vec!["-j", "install-strip"], true),
            ("make", vec!["-j2", "DESTDIR=/path"], false),
            ("make", vec!["-f", "sub.mk", "install-lib"], true),
            ("ninja", vec!["-k", "0", "-C", "output"], false),
            ("ninja", vec!["-f", "alt.ninja", "install-lib"], true),
        ] {
            let i = Instructions {
                install_args: args.iter().map(|s| s.to_string()).collect(),
                ..Instructions::default()
            };
            let cmd = layout(&i, &vars()).install_cmd(tool, &[]);
            assert_eq!(cmd.contains(&"install".to_string()), !target, "{cmd:?}");
            assert!(cmd.ends_with(&i.install_args));
        }
    }

    #[test]
    fn helper_engines() {
        let i = Instructions {
            arguments: vec!["--with x".into()],
            configure_pre: vec!["pre".into()],
            install_post: vec!["post".into()],
            ..Instructions::default()
        };
        let v = vars();
        let s = "/build/foo-1.0/work/foo-1.0";
        let l = layout(&i, &v);
        for (engine, call) in [
            ("python", "inherit python\npythonsetup"),
            ("perl", "inherit perl\nperlsetup"),
            ("waf", "inherit waf\ndowaf"),
        ] {
            assert_eq!(
                argvs(&l.steps(engine).unwrap()),
                [
                    format!("{s}: hooks pre"),
                    format!("{s}: hooks {call} '--with x'"),
                    format!("{s}: hooks post"),
                ]
            );
        }
        assert!(l.steps("scons").is_err());
    }

    #[test]
    fn none_runs_the_script_between_the_hooks() {
        let i = Instructions {
            configure_pre: vec!["a".into()],
            script: vec!["b".into()],
            install_post: vec!["c".into()],
            ..Instructions::default()
        };
        let v = vars();
        let s = "/build/foo-1.0/work/foo-1.0";
        assert_eq!(
            argvs(&layout(&i, &v).steps("none").unwrap()),
            [
                format!("{s}: hooks a"),
                format!("{s}: hooks b"),
                format!("{s}: hooks c")
            ]
        );
    }

    #[test]
    fn detects_engines() {
        let has = |files: &'static [&'static str]| move |f: &str| files.contains(&f);
        assert_eq!(
            detect_engine(has(&["CMakeLists.txt", "configure"]))
                .unwrap()
                .0,
            "cmake"
        );
        assert_eq!(
            detect_engine(has(&["configure.ac", "Makefile.am"])).unwrap(),
            ("autoconf", &["autoreconf"][..])
        );
        assert_eq!(detect_engine(has(&["setup.py"])).unwrap().0, "python");
        assert_eq!(detect_engine(has(&["Makefile.PL"])).unwrap().0, "perl");
        assert_eq!(detect_engine(has(&["Makefile"])).unwrap().0, "make");
        assert!(detect_engine(has(&["README"])).is_none());
        for e in ENGINES {
            let i = Instructions::default();
            let v = vars();
            assert!(layout(&i, &v).steps(e).is_ok(), "{e}");
        }
    }

    #[test]
    fn hook_environment() {
        let mut v = vars();
        v.insert("GONE".into(), "x".into());
        apply_hook_env(
            &mut v,
            b"PN=foo\0PV=1.0\0D=/build/foo-1.0/dist\0CPPFLAGS=-pipe -Wall -I/x\0NEW=a=b\0PWD=/tmp\0SHLVL=1\0BASH_FUNC_f%%=() { :; }\0",
        );
        assert_eq!(v["CPPFLAGS"], "-pipe -Wall -I/x");
        assert_eq!(v["NEW"], "a=b");
        assert!(!v.contains_key("GONE"));
        assert!(!v.contains_key("PWD"));
        assert!(!v.keys().any(|k| k.starts_with("BASH_FUNC")));

        let s = hook_script("importpkg zlib", "/build/x/.env");
        assert!(s.starts_with(HOOK_PRELUDE));
        assert!(s.contains("env -0 >/build/x/.env"));
        assert!(s.ends_with("importpkg zlib\n"));
    }
}
