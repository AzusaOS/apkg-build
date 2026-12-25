//! The promises the public API makes (see the crate's Stability section):
//! losing one of these fails the build.

use apkg_build::convert::Options;
use apkg_build::recipe::{
    BuildConfig, FileInfo, Instructions, Metadata, Package, Recipe, Script, Versions,
};
use apkg_build::stages::Manifest;
use apkg_build::{Port, Settings};

const fn send_sync<T: Send + Sync>() {}
const fn clone_debug<T: Clone + std::fmt::Debug>() {}
const fn data<T: Clone + std::fmt::Debug + Default + Eq>() {}
const fn serde<T: serde::Serialize + for<'de> serde::Deserialize<'de>>() {}

const _: () = {
    send_sync::<Settings>();
    send_sync::<Port>();
    send_sync::<Options>();
    send_sync::<Manifest>();
    send_sync::<Package>();
    send_sync::<Script>();
    send_sync::<Recipe>();
    send_sync::<BuildConfig>();
    send_sync::<Versions>();
    send_sync::<Instructions>();
    send_sync::<Metadata>();
    send_sync::<FileInfo>();

    clone_debug::<Settings>();
    clone_debug::<Port>();
    clone_debug::<Manifest>();
    clone_debug::<Package>();
    clone_debug::<Script>();

    data::<BuildConfig>();
    data::<Versions>();
    data::<Instructions>();
    data::<Metadata>();
    data::<FileInfo>();

    serde::<BuildConfig>();
    serde::<Versions>();
    serde::<Instructions>();
    serde::<Metadata>();
    serde::<FileInfo>();
    serde::<Manifest>();
};

#[test]
fn options_and_settings_are_built_without_literals() {
    let mut options = Options::default();
    options.dry_run = true;
    assert!(options.dry_run);
    let mut settings = Settings::new(apkg_build::host_arch());
    settings.jobs = Some(1);
    assert_eq!(settings.jobs, Some(1));
}

#[test]
fn serde_is_the_one_reexported() {
    // A user names serde through this crate, at the version it uses.
    fn takes<T: apkg_build::serde::Serialize>(_: &T) {}
    takes(&Metadata::default());
}
