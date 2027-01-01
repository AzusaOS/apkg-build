//! # apkg-build — build AzusaOS packages in a nixvm sandbox
//!
//! Read a `build.toml`, a legacy YAML recipe or a shell script from
//! [azusa-opensource-recipes]. The guest runs in [nixvm](https://docs.rs/nixvm)
//! on the signed Azusa package tree, a distribution root ([`Settings::bootstrap`])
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
//! ## Stability
//!
//! What is documented here is the API; the sandbox, image and nixvm plumbing
//! behind it is not, and changes freely. Later releases may add:
//!
//! - fields to [`Settings`], [`convert::Options`] and the [`recipe`] types,
//!   which are all `#[non_exhaustive]`: start from [`Settings::new`] or
//!   `Default::default()` and set fields, rather than writing a literal;
//! - variants to [`recipe::Recipe`] (also `#[non_exhaustive]`);
//! - functions, methods and modules.
//!
//! Every public type is `Send + Sync`, and the derives each one has (`Clone`,
//! `Debug`, `Default`, `PartialEq`/`Eq` on the recipe types) stay.
//! Errors are `String`s describing the failure.
//!
//! The one public dependency is [`serde`] (re-exported): the recipe types and
//! [`stages::Manifest`] implement `Serialize` and `Deserialize`, so a serde
//! major release would be a major release here.
//!
//! [azusa-opensource-recipes]: https://github.com/AzusaOS/azusa-opensource-recipes

mod util;

pub mod archive;
mod bootstrap;
mod build;
pub mod convert;
mod distfiles;
mod export;
mod fetch;
mod finalize;
mod image;
pub mod inspect;
mod ownmap;
mod parallel;
mod plan;
mod port;
pub mod recipe;
pub mod repo;
pub mod repology;
mod script;
mod shconv;
mod sources;
pub mod stages;
mod unsigned;
mod vm;

use std::path::{Path, PathBuf};

pub use bootstrap::PreparedRoot;
use build::{BuildEnv, GUEST_RECIPES};
pub use build::{Settings, refresh_hashes};
pub use distfiles::{Distfile, export_distfiles, export_distfiles_with_jobs, fetch_sources};
pub use port::{Port, TargetInfo};
/// The serde the recipe types and [`stages::Manifest`] implement.
pub use serde;

/// The architecture this machine runs natively (`amd64`, `arm64`…), the
/// default for [`Settings::new`]'s `arch`.
#[must_use]
pub fn host_arch() -> &'static str {
    vm::host_arch()
}

/// Canonical names of the built-in package targets, in display order.
pub fn architectures() -> impl Iterator<Item = &'static str> {
    vm::TARGETS.iter().map(|t| t.name)
}

/// Not API: what [`info!`] and the `apkg-build` binary reach, which may
/// change in any release.
#[doc(hidden)]
pub mod __private {
    pub use crate::recipe::write_atomic;
    pub use crate::util::{json_stdout, stdout, timestamp};
}
use recipe::Package;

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
    if !settings.prefer_script && pkg.has_config() {
        return BuildEnv::new(&pkg, settings, repo, build::Inputs::read(&pkg)?)?.build();
    }
    let script = pkg.select_script(settings.version.as_deref(), settings.prefer_script)?;
    if settings.strict || settings.upload_sources {
        return Err("strict verification and source uploads require a declarative recipe".into());
    }
    script::build(&pkg, &script, settings, repo)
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
    let mut env = vec![
        "HOME=/root".to_string(),
        format!("LC_ALL={}", settings.locale()),
        "PATH=/usr/sbin:/usr/bin:/sbin:/bin".into(),
    ];
    if let Some(epoch) = settings.source_date_epoch {
        env.push(format!("SOURCE_DATE_EPOCH={epoch}"));
    }
    let code = vm.interactive(&cwd, vec!["/bin/bash".into(), "-l".into()], &env);
    vm.cleanup(settings.keep);
    code
}
