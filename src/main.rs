//! apkg-build: build AzusaOS packages from the azusa-opensource-recipes
//! repository, in an AzusaOS userland run by nixvm.

mod build;
mod convert;
mod fetch;
mod finalize;
mod ownmap;
mod recipe;
mod repo;
mod repology;
mod script;
mod util;
mod vm;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

use crate::build::{BuildEnv, GUEST_BUILD, GUEST_RECIPES, Settings};
use crate::recipe::{Package, Recipe};

#[derive(Parser)]
#[command(
    version,
    about = "Build AzusaOS packages (.sh or build.toml recipes) in a nixvm sandbox"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Update (git pull) the recipes repository.
    Update,
    /// Build a package: `category/name`, or a name found in one category.
    Build {
        package: String,
        #[command(flatten)]
        opts: BuildOpts,
    },
    /// Open a shell in the build sandbox (in the package's recipe directory
    /// when one is given).
    Shell {
        package: Option<String>,
        #[command(flatten)]
        opts: BuildOpts,
    },
    /// Write build.toml from a package's .sh scripts (all packages with
    /// scripts and no build.toml when none is given).
    Convert { package: Option<String> },
    /// Replace build.yaml/metadata.yaml with build.toml/metadata.toml (all
    /// packages when none is given).
    Migrate { package: Option<String> },
    /// List packages with a newer upstream version (per Repology). Filters:
    /// `category/`, `category/name` or `name`.
    Outdated { filters: Vec<String> },
}

#[derive(Args)]
struct BuildOpts {
    /// Version to build (default: the latest).
    #[arg(short = 'V', long = "pkg-version", alias = "ver")]
    version: Option<String>,
    /// Target architecture: amd64 or arm64.
    #[arg(long, default_value_t = vm::host_arch().to_string())]
    arch: String,
    /// Build from the .sh script even if there is a build.toml.
    #[arg(long)]
    script: bool,
    /// Keep the build directory afterwards.
    #[arg(long)]
    keep: bool,
    /// Use only cached packages and downloads.
    #[arg(long)]
    offline: bool,
    /// Guest CPUs (default: all).
    #[arg(short, long)]
    jobs: Option<usize>,
    /// Guest memory ceiling, in GiB.
    #[arg(long)]
    mem: Option<u64>,
    /// Scripts: on failure, open a shell in the sandbox (DEBUG=1).
    #[arg(long)]
    debug: bool,
    /// Where packages are written [env: APKG_OUT] (default /tmp/apkg).
    #[arg(long)]
    out_dir: Option<PathBuf>,
    /// Host directory used as /build [env: APKG_BUILD_DIR] (default /build
    /// if writable, else ~/.cache/apkg-build/build).
    #[arg(long)]
    build_dir: Option<PathBuf>,
}

fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|h| h.join(".cache")))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("apkg-build")
}

fn writable_dir(p: &Path) -> bool {
    let probe = p.join(format!(".apkg-build-probe-{}", std::process::id()));
    std::fs::write(&probe, b"").is_ok_and(|()| std::fs::remove_file(&probe).is_ok())
}

impl BuildOpts {
    fn settings(&self) -> Settings {
        let cache = cache_dir();
        let build_root = self
            .build_dir
            .clone()
            .or_else(|| std::env::var_os("APKG_BUILD_DIR").map(PathBuf::from))
            .unwrap_or_else(|| {
                let b = Path::new(GUEST_BUILD);
                if writable_dir(b) {
                    b.to_path_buf()
                } else {
                    cache.join("build")
                }
            });
        let out_dir = self
            .out_dir
            .clone()
            .or_else(|| std::env::var_os("APKG_OUT").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("/tmp/apkg"));
        Settings {
            arch: self.arch.clone(),
            version: self.version.clone(),
            prefer_script: self.script,
            out_dir,
            build_root,
            cache_dir: cache,
            keep: self.keep,
            offline: self.offline,
            jobs: self.jobs,
            mem_gb: self.mem,
            debug: self.debug,
        }
    }
}

fn find(repo: &Path, name: &str) -> Result<Package, String> {
    info!("Using repository found in {}", repo.display());
    Package::find(repo, name)
}

fn cmd_build(repo: &Path, name: &str, opts: &BuildOpts) -> Result<(), String> {
    let pkg = find(repo, name)?;
    let settings = opts.settings();
    vm::arch_of(&settings.arch)?;
    let out = match pkg.recipe(settings.version.as_deref(), settings.prefer_script)? {
        Recipe::Toml(cfg) => BuildEnv::new(&pkg, &settings, repo, cfg)?.build()?,
        Recipe::Script(s) => script::build(&pkg, &s, &settings, repo)?,
    };
    if out.is_empty() {
        info!("Build finished, but no package was written");
    }
    for p in out {
        info!("Package: {}", p.display());
    }
    Ok(())
}

fn cmd_shell(repo: &Path, name: Option<&str>, opts: &BuildOpts) -> Result<i32, String> {
    let settings = opts.settings();
    let (cwd, tag) = match name {
        Some(n) => {
            let pkg = find(repo, n)?;
            (
                format!("{GUEST_RECIPES}/{}", pkg.full_name),
                format!("shell.{}", pkg.full_name.replace('/', ".")),
            )
        }
        None => (GUEST_RECIPES.to_string(), "shell".to_string()),
    };
    let vm = settings.vm(repo, &tag)?;
    info!(
        "Shell in the {} sandbox; the recipes are at {GUEST_RECIPES}, /build is {}",
        settings.arch,
        settings.build_root.display()
    );
    let env = [
        "HOME=/root".to_string(),
        "LC_ALL=C.utf8".into(),
        "PATH=/usr/sbin:/usr/bin:/sbin:/bin".into(),
    ];
    let code = vm.interactive(&cwd, vec!["/bin/bash".into(), "-l".into()], &env);
    vm.cleanup();
    code
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let repo = match repo::ensure() {
        Ok(p) => p,
        Err(e) => {
            info!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let res: Result<i32, String> = match &cli.cmd {
        Cmd::Update => repo::update().map(|()| 0),
        Cmd::Build { package, opts } => cmd_build(&repo, package, opts)
            .map(|()| 0)
            .map_err(|e| format!("build failed: {e}")),
        Cmd::Shell { package, opts } => cmd_shell(&repo, package.as_deref(), opts),
        Cmd::Convert { package: Some(p) } => find(&repo, p)
            .and_then(|pkg| convert::convert_package(&pkg))
            .map(|()| 0)
            .map_err(|e| format!("conversion failed: {e}")),
        Cmd::Convert { package: None } => {
            convert::convert_all(&repo, 0);
            Ok(0)
        }
        Cmd::Migrate { package: Some(p) } => find(&repo, p)
            .and_then(|pkg| convert::migrate_package(&pkg))
            .map(|()| 0),
        Cmd::Migrate { package: None } => {
            let (ok, failed) = convert::migrate_all(&repo);
            info!("Migrated {ok} packages, {failed} failed");
            Ok(i32::from(failed > 0))
        }
        Cmd::Outdated { filters } => {
            repology::run(&repo, filters);
            Ok(0)
        }
    };
    match res {
        Ok(0) => ExitCode::SUCCESS,
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            info!("{e}");
            ExitCode::FAILURE
        }
    }
}
