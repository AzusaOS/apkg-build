//! # apkg-build — build AzusaOS packages in a nixvm sandbox
//!
//! Builds packages of the [azusa-opensource-recipes] repository: either
//! from a `build.toml` (download, patch, configure with autoconf, CMake or
//! Meson, compile, install), or by running a package's `{name}-{version}.sh`
//! script as it is. Everything runs in an AzusaOS userland that
//! [nixvm](https://docs.rs/nixvm) runs from the signed package repository:
//! no root, no container runtime, no VM image. The results are the
//! `.squashfs` sub-packages (`core`, `libs`, `dev`, `doc`, …) AzusaOS
//! installs.
//!
//! ```no_run
//! use apkg_build::{Settings, build_package, repo};
//!
//! let recipes = repo::ensure()?;
//! let mut settings = Settings::new("amd64");
//! settings.jobs = Some(8);
//! for pkg in build_package(&recipes, "sys-libs/zlib", &settings)? {
//!     println!("{}", pkg.display());
//! }
//! # Ok::<(), String>(())
//! ```
//!
//! Progress goes to stderr, with a timestamp per line ([`info!`]); build
//! tools' output goes to stdout and stderr as it comes.
//!
//! The modules give access to the parts: [`recipe`] reads recipes,
//! [`build`] runs a `build.toml` build, [`vm`] is the sandbox, [`convert`]
//! writes `build.toml` from scripts or the former YAML files, and
//! [`repology`] compares versions with upstream's.
//!
//! [azusa-opensource-recipes]: https://github.com/AzusaOS/azusa-opensource-recipes

pub mod util;

pub mod bootstrap;
pub mod build;
pub mod convert;
pub mod fetch;
mod finalize;
pub mod image;
pub mod inspect;
pub mod ownmap;
mod plan;
pub mod recipe;
pub mod repo;
pub mod repology;
mod script;
mod shconv;
mod sources;
pub mod vm;

use std::path::{Path, PathBuf};

use build::{BuildEnv, GUEST_RECIPES};
pub use build::{Settings, refresh_hashes};
use recipe::{Package, Recipe};

/// Build package `name` (`category/name`, or a name found in one category)
/// of the recipes repository at `repo`; returns the packages written to
/// [`Settings::out_dir`].
///
/// # Errors
/// An unknown package or version, or a failed build, described.
pub fn build_package(repo: &Path, name: &str, settings: &Settings) -> Result<Vec<PathBuf>, String> {
    if settings.offline && settings.upload_sources {
        return Err("cannot upload sources offline".into());
    }
    let pkg = Package::find(repo, name)?;
    vm::arch_of(&settings.arch)?;
    match pkg.recipe(settings.version.as_deref(), settings.prefer_script)? {
        Recipe::Toml(cfg) => BuildEnv::new(&pkg, settings, repo, cfg)?.build(),
        Recipe::Script(_) if settings.strict || settings.upload_sources => {
            Err("strict verification and source uploads require a declarative recipe".into())
        }
        Recipe::Script(s) => script::build(&pkg, &s, settings, repo),
    }
}

/// Run an interactive login shell in the build sandbox of `settings`, in
/// package `name`'s recipe directory when given (else the repository's);
/// returns the shell's exit code.
///
/// # Errors
/// An unknown package, or a sandbox that couldn't start.
pub fn shell(repo: &Path, name: Option<&str>, settings: &Settings) -> Result<i32, String> {
    let (cwd, tag) = match name {
        Some(n) => {
            let pkg = Package::find(repo, n)?;
            (
                format!("{GUEST_RECIPES}/{}", pkg.full_name),
                format!("shell.{}", pkg.full_name.replace('/', ".")),
            )
        }
        None => (GUEST_RECIPES.to_string(), "shell".to_string()),
    };
    let vm = settings.vm(repo, &tag)?;
    info!(
        "Shell in the {} sandbox; the recipes are at {GUEST_RECIPES}, /build is in {}",
        settings.arch,
        vm.image().path().display()
    );
    let env = [
        "HOME=/root".to_string(),
        "LC_ALL=C.utf8".into(),
        "PATH=/usr/sbin:/usr/bin:/sbin:/bin".into(),
    ];
    let code = vm.interactive(&cwd, vec!["/bin/bash".into(), "-l".into()], &env);
    vm.cleanup(settings.keep);
    code
}
