//! End-to-end fixtures for an amd64 Debian bootstrap with its tools already cached.
//! Run with cargo test --locked --offline --test guest -- --ignored --test-threads=1.
//! No external recipes checkout or host SquashFS tools are needed.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use apkg_build::{Settings, build_package, convert, recipe::Package};
use nixvm::fs::{FsToolMount, MountFs};
use sha2::{Digest, Sha256};

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    settings: Settings,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!("apkg-guest-{label}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let repo = root.join("recipes");
        let mut settings = Settings::new("amd64");
        settings.bootstrap = Some("debian".to_string());
        settings.offline = true;
        settings.jobs = Some(2);
        settings.disk_size = 256 << 20;
        settings.out_dir = root.join("out");
        settings.build_root = root.join("build");
        // Share only the warmed image and tool caches. Downloads, VM state and
        // outputs belong to this fixture, even when testing the old distfiles layout.
        let cache = root.join("cache");
        fs::create_dir_all(cache.join("distfiles")).unwrap();
        for dir in ["images", "bootstrap"] {
            symlink(settings.cache_dir.join(dir), cache.join(dir)).unwrap();
        }
        settings.cache_dir = cache;
        let f = Self {
            root,
            repo,
            settings,
        };
        f.write(
            "common/init.sh",
            r#"
set -eo pipefail
D=${D:-/build/dist}
ARCH=${ARCH:-amd64}
skipsymlinks() { SKIPSYMLINKS=true; }
finalize() {
    local name=fixture.demo.core.1.linux.amd64
    local core="$D/pkg/main/$name"
    if [[ -n ${SKIPSYMLINKS:-} ]]; then touch "$core/.skipsymlinks"; fi
    if [[ -z ${KEEP_LA_FILES:-} ]]; then rm -f "$core/marker.la"; fi
    mksquashfs "$core" "/tmp/apkg/$name.squashfs" -all-root -nopad -noappend -processors 1
}
"#,
        );
        f
    }

    fn write(&self, file: &str, content: &str) -> PathBuf {
        let path = self.repo.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn build(&self, pkg: &str) -> Result<Vec<PathBuf>, String> {
        build_package(&self.repo, pkg, &self.settings)
    }

    fn one(&self, pkg: &str) -> PathBuf {
        let mut made = self.build(pkg).unwrap();
        assert_eq!(made.len(), 1, "{made:?}");
        made.pop().unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn file(image: &Path, name: &str) -> Vec<u8> {
    let mut fs = FsToolMount::open_squashfs(image).unwrap();
    let attr = fs
        .stat(name)
        .unwrap_or_else(|| panic!("missing {name} in {}", image.display()));
    let mut data = vec![0; attr.size as usize];
    if !data.is_empty() {
        assert_eq!(fs.read_at(name, 0, &mut data).unwrap(), data.len());
    }
    data
}

#[test]
#[ignore = "warm Debian amd64 bootstrap, then cargo test --test guest -- --ignored"]
fn make_hooks_yaml_epoch_and_reloaded_aliases() {
    let f = Fixture::new("make");
    let recipe = f.write(
        "fixture/demo/build.yaml",
        r#"
versions:
  list: ["1.2"]
build:
  - version: "*"
    engine: make
    prepare: cp "$FILESDIR/Makefile" .
    compile_pre: export MY_FLAG=42
    compile_args: ["FLAG=$MY_FLAG"]
    install_pre: export MY_INSTALL=installed
    install_args: ["-j", "2", "RESULT=$MY_INSTALL"]
    archive_load: true
    post_load: |
      cmp /pkg/main/fixture.demo.core/report /pkg/main/fixture.demo.core.linux.amd64/report
      cp /pkg/main/fixture.demo.core/report "$D/pkg/main/$PKG.core.$PVRF/post"
"#,
    );
    fs::File::open(recipe)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_001))
        .unwrap();
    f.write("fixture/demo/files/Makefile", r#"
all:
	printf '%s\n' "$(FLAG)" > compiled
install:
	mkdir -p "$(DESTDIR)/pkg/main/$(PKG).core.$(PVRF)"
	printf '%s\n' "$$(cat compiled)" "$(RESULT)" "$(SOURCE_DATE_EPOCH)" > "$(DESTDIR)/pkg/main/$(PKG).core.$(PVRF)/report"
"#);
    let image = f.one("fixture/demo");
    assert_eq!(file(&image, "report"), b"42\ninstalled\n1700000001\n");
    assert_eq!(file(&image, "post"), file(&image, "report"));
}

#[test]
#[ignore = "warm Debian amd64 bootstrap, then cargo test --test guest -- --ignored"]
fn checked_bad_archive_fails_unless_extraction_is_disabled() {
    let mut f = Fixture::new("extract");
    f.settings.strict = true;
    let bytes = b"not a gzip stream\n";
    fs::write(f.settings.cache_dir.join("distfiles/bad.tar.gz"), bytes).unwrap();
    f.write(
        "fixture/demo/metadata.toml",
        &format!(
            "[files.\"bad.tar.gz\"]\nsize = {}\nhashes.sha256 = \"{}\"\n",
            bytes.len(),
            hex::encode(Sha256::digest(bytes)),
        ),
    );
    let recipe = r#"
[versions]
list = ["1"]
[[build]]
version = "*"
outputs = ["core"]
source = ["https://example.invalid/bad.tar.gz"]
script = '''
mkdir -p "$D/pkg/main/$PKG.core.$PVRF"
cp bad.tar.gz "$D/pkg/main/$PKG.core.$PVRF/payload"
'''
"#;
    f.write("fixture/demo/build.toml", recipe);
    let err = f.build("fixture/demo").unwrap_err();
    assert!(err.contains("extracting bad.tar.gz"), "{err}");
    assert!(fs::read_dir(&f.settings.build_root).unwrap().all(|entry| {
        entry
            .unwrap()
            .path()
            .extension()
            .is_none_or(|ext| ext != "ext4")
    }));
    f.write(
        "fixture/demo/build.toml",
        &format!("{recipe}\noptions = ['no_extract']\n"),
    );
    assert_eq!(file(&f.one("fixture/demo"), "payload"), bytes);
}

#[test]
#[ignore = "warm Debian amd64 bootstrap, then cargo test --test guest -- --ignored"]
fn empty_builds_and_unrelated_outputs() {
    let mut f = Fixture::new("empty");
    f.write("fixture/demo/demo-1.sh", "exit 0\n");
    let err = f.build("fixture/demo").unwrap_err();
    assert!(err.contains("no matching packages"), "{err}");
    f.settings.allow_empty = true;
    assert!(f.build("fixture/demo").unwrap().is_empty());
    f.write(
        "fixture/demo/build.toml",
        "[versions]\nlist=['1']\n[[build]]\nversion='*'\nscript='true'",
    );
    assert!(f.build("fixture/demo").unwrap().is_empty());
    let recipe = r#"
[versions]
list = ["1"]
[[build]]
version = "*"
outputs = ["core"]
script = "mkdir -p $D/pkg/main"
"#;
    f.write("fixture/demo/build.toml", recipe);
    let err = f.build("fixture/demo").unwrap_err();
    assert!(err.contains("no matching packages"), "{err}");
    f.write(
        "fixture/demo/build.toml",
        &recipe.replace(
            "mkdir -p $D/pkg/main",
            "mkdir -p $D/pkg/main/{fixture.other,fixture.demo}.core.$PVRF && touch $D/pkg/main/{fixture.other,fixture.demo}.core.$PVRF/file",
        ),
    );
    f.settings.allow_empty = false;
    f.settings.strict = true;
    let err = f.build("fixture/demo").unwrap_err();
    assert!(
        err.contains("unexpected package output fixture.other."),
        "{err}"
    );
    assert!(fs::read_dir(&f.settings.out_dir).unwrap().next().is_none());
    f.settings.strict = false;
    let made = f.one("fixture/demo");
    assert_eq!(
        made.file_name().unwrap(),
        "fixture.demo.core.1.linux.amd64.squashfs"
    );
    assert_eq!(fs::read_dir(&f.settings.out_dir).unwrap().count(), 1);
}

#[test]
#[ignore = "warm Debian amd64 bootstrap, then cargo test --test guest -- --ignored"]
fn converted_script_preserves_payload_and_conditional_flags() {
    let f = Fixture::new("convert");
    f.write(
        "fixture/demo/demo-1.sh",
        r#"#!/bin/bash
source "../../common/init.sh"
core="$D/pkg/main/fixture.demo.core.1.linux.amd64"
mkdir -p "$core"
echo payload > "$core/data"
echo keep > "$core/marker.la"
if [[ $ARCH == amd64 ]]; then
    skipsymlinks
    KEEP_LA_FILES=$ARCH
fi
finalize
"#,
    );
    let contents = |image: &Path| {
        let mut fs = FsToolMount::open_squashfs(image).unwrap();
        let names = fs.readdir("").unwrap();
        assert_eq!(names.len(), 3, "{names:?}");
        [
            file(image, "data"),
            file(image, "marker.la"),
            file(image, ".skipsymlinks"),
        ]
    };
    let original = contents(&f.one("fixture/demo"));
    assert_eq!(
        original,
        [b"payload\n".to_vec(), b"keep\n".to_vec(), vec![]]
    );
    let pkg = Package::find(&f.repo, "fixture/demo").unwrap();
    convert::convert_package(&pkg).unwrap();
    assert!(pkg.has_toml());
    let converted = contents(&f.one("fixture/demo"));
    assert_eq!(converted, original);
}

#[test]
#[ignore = "warm Debian amd64 bootstrap, then cargo test --test guest -- --ignored"]
fn unsigned_directory_uses_newest_version_for_both_aliases() {
    let mut f = Fixture::new("unsigned");
    f.write(
        "fixture/demo/build.toml",
        r#"
[[build]]
version = "*"
script = '''
mkdir -p "$D/pkg/main/$PKG.core.$PVRF"
echo "$PV" > "$D/pkg/main/$PKG.core.$PVRF/version"
'''
"#,
    );
    for v in ["2", "10"] {
        f.settings.version = Some(v.into());
        f.one("fixture/demo");
    }
    f.settings.unsigned = vec![f.settings.out_dir.clone()];
    f.settings.version = Some("1".into());
    f.write(
        "fixture/client/build.toml",
        r#"
[[build]]
version = "*"
script = '''
mkdir -p "$D/pkg/main/$PKG.core.$PVRF"
cat /pkg/main/fixture.demo.core/version \
    /pkg/main/fixture.demo.core.linux.amd64/version \
    /pkg/main/fixture.demo.core.2/version > "$D/pkg/main/$PKG.core.$PVRF/versions"
'''
"#,
    );
    assert_eq!(file(&f.one("fixture/client"), "versions"), b"10\n10\n2\n");
}
