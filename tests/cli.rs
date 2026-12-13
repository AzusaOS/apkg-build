#![cfg(feature = "cli")]

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "apkg-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_apkg-build"));
        command
            .env("APKG_RECIPES", self.0.join("recipes"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            .env("APKG_BUILD_DIR", self.0.join("disks"))
            .env("APKG_OUT", self.0.join("out"))
            .env("NIXVM_CACHE", self.0.join("nixvm"));
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn offline_never_invokes_git_to_clone() {
    let fixture = Fixture::new();
    for args in [
        &["build", "--bootstrap", "demo/test", "--offline"][..],
        &["build", "demo/test", "--bootstrap=alpine", "--offline"],
        &["shell", "--offline"],
    ] {
        let result = fixture.cli().env("PATH", "").args(args).output().unwrap();
        assert_eq!(result.status.code(), Some(1));
        let err = String::from_utf8_lossy(&result.stderr);
        assert!(err.contains("no local recipes directory"), "{err}");
        assert!(!err.contains("git clone"), "{err}");
        assert!(!fixture.0.join("recipes").exists());
    }
}

#[test]
fn extra_tools_need_bootstrap() {
    let result = Fixture::new()
        .cli()
        .args(["build", "demo/pkg", "--bootstrap-pkg", "foo"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&result.stderr).contains("--bootstrap"));
}
