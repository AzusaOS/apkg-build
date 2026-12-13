//! apkg-build: build AzusaOS packages from the azusa-opensource-recipes
//! repository, in an AzusaOS userland run by nixvm.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use apkg_build::recipe::Package;
use apkg_build::{Settings, convert, info, repo, repology, vm};
use clap::{Args, Parser, Subcommand};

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
    /// Target architecture: amd64, arm64, 386, or arm (--bootstrap only).
    #[arg(long, default_value_t = vm::host_arch().to_string())]
    arch: String,
    /// Build from the .sh script even if there is a build.toml.
    #[arg(long)]
    script: bool,
    /// Keep the build's disk image afterwards (to look into what it did).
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
    /// Where the builds' disk images are made [env: APKG_BUILD_DIR]
    /// (default ~/.cache/apkg-build/build).
    #[arg(long)]
    build_dir: Option<PathBuf>,
    /// The most a build can write to its disk, in GiB (default 128): the
    /// image is sparse, so it only takes what's written.
    #[arg(long, value_name = "GIB")]
    disk_size: Option<u64>,
    /// Bootstrap mode: build on a distribution's root instead of AzusaOS's,
    /// without apkg (to start a new architecture, or while apkg or a
    /// critical package is broken). IMAGE: debian (the default), alpine, or
    /// a registry reference. Only --unsigned packages are in /pkg/main.
    #[arg(long, value_name = "IMAGE", num_args = 0..=1, require_equals = true, default_missing_value = "debian")]
    bootstrap: Option<String>,
    /// Bootstrap mode: a package of the distribution to install with the
    /// build tools; repeatable.
    #[arg(long, value_name = "NAME", requires = "bootstrap")]
    bootstrap_pkg: Vec<String>,
    /// An unsigned package the build sees in /pkg/main, over the
    /// repository's (to build against one not released yet): a
    /// `<name>.<os>.<arch>.squashfs` file or a directory of them; repeatable.
    #[arg(long, value_name = "PATH")]
    unsigned: Vec<PathBuf>,
}

impl BuildOpts {
    fn settings(&self) -> Settings {
        let mut s = Settings::new(&self.arch);
        s.version.clone_from(&self.version);
        s.prefer_script = self.script;
        if let Some(d) = &self.out_dir {
            s.out_dir.clone_from(d);
        }
        if let Some(d) = &self.build_dir {
            s.build_root.clone_from(d);
        }
        if let Some(g) = self.disk_size {
            s.disk_size = g << 30;
        }
        s.keep = self.keep;
        s.offline = self.offline;
        s.jobs = self.jobs;
        s.mem_gb = self.mem;
        s.debug = self.debug;
        s.unsigned.clone_from(&self.unsigned);
        s.bootstrap.clone_from(&self.bootstrap);
        s.bootstrap_packages.clone_from(&self.bootstrap_pkg);
        s
    }
}

fn find(repo: &Path, name: &str) -> Result<Package, String> {
    info!("Using repository found in {}", repo.display());
    Package::find(repo, name)
}

fn cmd_build(repo: &Path, name: &str, opts: &BuildOpts) -> Result<(), String> {
    info!("Using repository found in {}", repo.display());
    let out = apkg_build::build_package(repo, name, &opts.settings())?;
    for p in out {
        info!("Package: {}", p.display());
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let offline = match &cli.cmd {
        Cmd::Build { opts, .. } | Cmd::Shell { opts, .. } => opts.offline,
        _ => false,
    };
    let repo = match repo::ensure_with_offline(offline) {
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
        Cmd::Shell { package, opts } => {
            apkg_build::shell(&repo, package.as_deref(), &opts.settings())
        }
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
