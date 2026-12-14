//! # apkg-build — build AzusaOS packages in a nixvm sandbox
//!
//! Read a `build.toml`, a legacy YAML recipe or a shell script from
//! [azusa-opensource-recipes]. The guest runs in [nixvm](https://docs.rs/nixvm)
//! on the signed Azusa package tree, a [distribution root](crate::bootstrap)
//! or an unsigned package set. [`stages::Manifest`] builds a three-stage
//! toolchain without an external recipes repository.
//! Each build gets its own sparse disk and exports SquashFS subpackages.
//! The host handles downloads, recipe metadata and export.
//!
//! ```no_run
//! use apkg_build::{Settings, build_package, inspect, repo};
//!
//! let recipes = repo::ensure()?;
//! let mut settings = Settings::new("amd64");
//! settings.jobs = Some(8);
//! inspect::check(&recipes, "sys-libs/zlib", &settings)?;
//! for pkg in build_package(&recipes, "sys-libs/zlib", &settings)? {
//!     println!("{}", pkg.display());
//! }
//! # Ok::<(), String>(())
//! ```
//!
//! Use [`inspect::plan`] to preview commands without starting the guest.
//! For local builds, combine [`repo::ensure_with_offline`] with [`Settings::offline`].
//! Normal declarative builds can record new hashes in the checkout.
//! [`Settings::strict`] requires existing hashes and declared output names.
//! [`refresh_hashes`] explicitly replaces hashes using upstream sources.
//!
//! [`convert`] previews and writes recipes. [`repology`] compares upstream
//! versions. Progress goes to stderr via [`info!`] and build tools inherit
//! stdout and stderr.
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
pub mod stages;
mod unsigned;
pub mod vm;

use std::path::{Path, PathBuf};

use build::{BuildEnv, GUEST_BUILD, GUEST_RECIPES};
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
    settings.target()?;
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
        format!("LC_ALL={}", settings.locale()),
        if settings.bootstrap.is_some() && settings.target()?.name == "386" {
            format!("PATH={GUEST_BUILD}/bin:/usr/sbin:/usr/bin:/sbin:/bin")
        } else {
            "PATH=/usr/sbin:/usr/bin:/sbin:/bin".into()
        },
    ];
    let code = vm.interactive(&cwd, vec!["/bin/bash".into(), "-l".into()], &env);
    vm.cleanup(settings.keep);
    code
}
