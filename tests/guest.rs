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
        Self::with_settings(label, Settings::new("amd64"))
    }

    fn with_settings(label: &str, mut settings: Settings) -> Self {
        let root = std::env::temp_dir().join(format!("apkg-guest-{label}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let repo = root.join("recipes");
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
fn failed_hooks_and_source_pipelines_never_publish() {
    let mut f = Fixture::new("hook-failures");
    f.settings.strict = true;
    let recipe = r#"
[versions]
list = ["1"]
[[build]]
version = "*"
outputs = ["core"]
script = '''
false | true
mkdir -p "$D/pkg/main/$PKG.core.$PVRF"
'''
"#;
    f.write("fixture/demo/build.toml", recipe);
    fs::remove_file(f.repo.join("common/init.sh")).unwrap();
    assert!(f.build("demo").unwrap_err().contains("hook"));
    for init in [":", "set +eo pipefail", "set +e\nfalse"] {
        f.write("common/init.sh", init);
        assert!(f.build("demo").unwrap_err().contains("hook"));
    }
    f.write("common/init.sh", ":");
    for snippet in ["false; true", "false | true"] {
        f.write(
            "fixture/demo/build.toml",
            &format!("{recipe}\nsource_script = ['{snippet}']"),
        );
        assert!(f.build("demo").unwrap_err().contains("source_script"));
    }
    assert_eq!(fs::read_dir(&f.settings.out_dir).unwrap().count(), 0);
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
      test /pkg/main/fixture.demo.core/report -ef /pkg/main/fixture.demo.core/hard
      test "$(stat -c %Y /pkg/main/fixture.demo.core/report)" = 1700000001
      test -p /pkg/main/fixture.demo.core/pipe
      echo changed > "$D/pkg/main/$PKG.core.$PVRF/report"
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
	cd "$(DESTDIR)/pkg/main/$(PKG).core.$(PVRF)" && ln report hard && mkfifo pipe && touch -d @1800000000 report
"#);
    let image = f.one("fixture/demo");
    assert_eq!(file(&image, "post"), b"42\ninstalled\n1700000001\n");
    assert_eq!(file(&image, "report"), b"changed\n");
    assert_eq!(file(&image, "hard"), file(&image, "report"));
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
    let mut f = Fixture::new("convert");
    f.settings.source_date_epoch = Some(1_700_002_222);
    f.write(
        "fixture/demo/demo-1.sh",
        r#"#!/bin/bash
source "../../common/init.sh"
core="$D/pkg/main/fixture.demo.core.1.linux.amd64"
mkdir -p "$core"
echo "payload $SOURCE_DATE_EPOCH" > "$core/data"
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
        [b"payload 1700002222\n".to_vec(), b"keep\n".to_vec(), vec![]]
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
    let old = f
        .settings
        .out_dir
        .join("fixture.demo.core.2.linux.amd64.squashfs");
    // Distinguish an exact match from portable fallbacks by their contents.
    for name in [
        "fixture.demo.core.10.linux.any",
        "fixture.demo.core.10.any.any",
        "fixture.demo.core.11.linux.arm",
        "fixture.data.src.1.any.any",
        "fixture.headers.src.1.linux.any",
    ] {
        fs::copy(&old, f.settings.out_dir.join(format!("{name}.squashfs"))).unwrap();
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
    /pkg/main/fixture.demo.core.2/version \
    /pkg/main/fixture.demo.core.linux.any/version \
    /pkg/main/fixture.data.src/version \
    /pkg/main/fixture.headers.src.1.linux.any/version > "$D/pkg/main/$PKG.core.$PVRF/versions"
'''
"#,
    );
    assert_eq!(
        file(&f.one("fixture/client"), "versions"),
        b"10\n10\n2\n2\n2\n2\n"
    );
}

#[test]
#[ignore = "requires a cached Debian amd64 bootstrap"]
fn three_stages_without_a_database() {
    exercise_stages(Fixture::new("stages"), Settings::new("arm"));
}

#[test]
#[ignore = "requires a cached Debian amd64 bootstrap"]
fn three_stages_of_a_new_port_without_a_database() {
    let text = r#"
name = "x86_64_local"
abi = "amd64"
chost = "x86_64-local-linux-gnu"
gcc_options = ["--with-arch=x86-64-v2"]
"#;
    let settings = Settings::for_port(apkg_build::Port::parse(text).unwrap());
    let changed = text.replace("x86-64-v2", "x86-64-v3");
    let different = Settings::for_port(apkg_build::Port::parse(&changed).unwrap());
    exercise_stages(Fixture::with_settings("port", settings), different);
}

fn exercise_stages(mut f: Fixture, mut other: Settings) {
    use apkg_build::stages::Manifest;
    let arch = f.settings.arch.clone();
    // Stand in for the compiler build with a minimal runtime copied once from
    // the seed. Both recipes can observe which generation is actually mounted.
    let text = r#"
epoch = 1700000000
verify = '''
test ! -e /etc/debian_version
test -x "/lib$LIBSUFFIX/$GLIBC_LOADER"
test "$BOOTSTRAP_ABI" = amd64
if [[ $ARCH = x86_64_local ]]; then
    test "$CHOST" = x86_64-local-linux-gnu
    test "$BOOTSTRAP_GCC_OPTIONS" = --with-arch=x86-64-v2
fi
read -r n < /pkg/main/sys-libs.glibc.core/generation
read -r m < /pkg/main/fixture.probe.core/generation
test "$n" = "$APKG_STAGE" && test "$m" = "$APKG_STAGE"
'''
[[package]]
name = "sys-libs/glibc"
version = "1"
outputs = ["core", "libs"]
script = '''
test "$SOURCE_DATE_EPOCH" = 1700000000
mkdir -p "$D$core" "$D$libs"
if [[ -e /etc/debian_version ]]; then
    test "$APKG_STAGE" = 1
    mkdir -p "$D$core/bin" "$D$core/sbin" "$D$libs/$libdir"
    cp -L /sbin/ldconfig "$D$core/sbin/"
    cp -L "$(gcc -print-file-name=libgcc_s.so.1)" "$D$libs/$libdir/"
    for name in bash env setarch mksquashfs mkdir cp; do
        path=$(command -v "$name")
        cp -L "$path" "$D$core/bin/$name"
        for file in $(ldd "$path" | awk '{for(i=1;i<=NF;i++) if ($i ~ /^\//) print $i}'); do
            cp -L "$file" "$D$libs/$libdir/"
        done
    done
else
    test ! -e /etc/debian_version
    read -r n < /pkg/main/fixture.probe.core/generation
    test "$n" = "$(((APKG_STAGE + 1) % 3 + 1))"
    cp -a "$core/bin" "$core/sbin" "$D$core/"
    cp -a "$libs/$libdir" "$D$libs/"
fi
echo "$APKG_STAGE" >"$D$core/generation"
'''
[[package]]
name = "fixture/probe"
version = "1"
outputs = ["core"]
script = '''
read -r n < /pkg/main/sys-libs.glibc.core/generation
if [[ $APKG_STAGE = 1 ]]; then
    test "$n" = 1
else
    test "$n" = "$((APKG_STAGE - 1))"
    test ! -e /etc/debian_version
fi
mkdir -p "$D$core"
echo "$APKG_STAGE" >"$D$core/generation"
'''
"#;
    let manifest = Manifest::parse(text).unwrap();
    let root = f.settings.prepare_bootstrap().unwrap();
    assert!(root.root.is_file() && root.tools.is_file());
    assert_eq!(root.target.name, arch);
    assert!(
        !manifest
            .run_batch(&f.settings, 1, false, 1, Some(1))
            .unwrap()
    );
    assert_eq!(manifest.verify_recorded(&f.settings, 3).unwrap(), 2);
    assert!(
        manifest
            .verify(&f.settings, 1)
            .unwrap_err()
            .contains("incomplete")
    );
    let partial = manifest.status(&f.settings.out_dir).unwrap();
    assert_eq!(partial.completed_jobs, 1);
    assert_eq!(partial.guest_checks_passed, Some(vec![]));
    assert!(
        manifest
            .run_batch(&f.settings, 1, true, 1, Some(1))
            .unwrap()
    );
    let recipes = f.settings.out_dir.join(".recipes");
    let preview = apkg_build::inspect::preview(&recipes, "fixture/probe", &f.settings).unwrap();
    assert_eq!(preview.version, "1");
    f.settings.cache_dir = f.root.join("no-distro");
    let lock = fs::File::open(&f.settings.out_dir).unwrap();
    lock.try_lock().unwrap();
    let status = manifest.status(&f.settings.out_dir).unwrap();
    assert_eq!(
        (status.completed_jobs, status.total_jobs, status.archives),
        (2, 6, 3)
    );
    assert_eq!(status.image_digest, Some(root.manifest_digest));
    assert_eq!(status.guest_checks_passed, Some(vec![1]));
    assert_eq!(status.jobs.len(), 2);
    assert_eq!(status.jobs[1].package, "fixture/probe");
    let elapsed = status.jobs[1].elapsed_ms.unwrap();
    let pending = status.next.unwrap();
    assert_eq!(
        (pending.stage, pending.package.as_str()),
        (2, "sys-libs/glibc")
    );
    assert!(
        manifest
            .verify(&f.settings, 1)
            .unwrap_err()
            .contains("lock")
    );
    drop(lock);
    let mut single = f.settings.clone();
    single.jobs = Some(1);
    manifest.verify(&single, 1).unwrap();
    manifest.verify(&f.settings, 1).unwrap();
    let failing = Manifest::parse(&text.replace("verify = '''", "verify = '''\nexit 1")).unwrap();
    assert_eq!(
        failing
            .status(&f.settings.out_dir)
            .unwrap()
            .guest_checks_passed,
        Some(vec![])
    );
    assert!(
        failing
            .run(&f.settings, 1, true)
            .unwrap_err()
            .contains("self-host check")
    );
    // An interrupted or failed retry must not leave a stale success marker.
    assert_eq!(
        manifest
            .status(&f.settings.out_dir)
            .unwrap()
            .guest_checks_passed,
        Some(vec![])
    );
    manifest.verify(&f.settings, 1).unwrap();
    assert!(
        manifest
            .verify(&f.settings, 3)
            .unwrap_err()
            .contains("incomplete")
    );
    assert!(
        manifest
            .run(&f.settings, 3, false)
            .unwrap_err()
            .contains("not empty")
    );
    other.out_dir.clone_from(&f.settings.out_dir);
    other.offline = true;
    assert!(
        manifest
            .run(&other, 1, true)
            .unwrap_err()
            .contains("target")
    );
    let changed = Manifest::parse(&text.replace("version = \"1\"", "version = \"2\"")).unwrap();
    assert!(
        changed
            .run(&f.settings, 3, true)
            .unwrap_err()
            .contains("recipe")
    );
    assert!(
        !manifest
            .run_batch(&f.settings, 3, true, 2, Some(3))
            .unwrap()
    );
    assert_eq!(manifest.verify_recorded(&f.settings, 3).unwrap(), 8);
    let partial = manifest.status(&f.settings.out_dir).unwrap();
    assert_eq!(partial.completed_jobs, 5);
    assert_eq!(partial.guest_checks_passed, Some(vec![1, 2]));
    assert!(!partial.archives_verified);
    let recorded = manifest.verify_status(&f.settings, 3, true).unwrap();
    assert!(recorded.archives_verified);
    assert_eq!(recorded.jobs.len(), 5);
    assert_eq!(recorded.jobs[4].stage, 3);
    assert_eq!(recorded.jobs[4].version, "1");
    assert_eq!(recorded.jobs[4].files.len(), 2);
    assert_eq!(recorded.jobs[4].recipe_sha256.len(), 64);
    assert_eq!(recorded.next.unwrap().package, "fixture/probe");
    let first = manifest.verify_status(&f.settings, 1, false).unwrap();
    assert_eq!(
        (first.completed_jobs, first.total_jobs, first.archives),
        (2, 2, 3)
    );
    assert!(first.next.is_none());
    assert_eq!(first.guest_checks_passed, Some(vec![1]));
    manifest.run_with_jobs(&f.settings, 3, true, 2).unwrap();
    manifest.verify(&f.settings, 3).unwrap();
    let status = manifest.status(&f.settings.out_dir).unwrap();
    assert!(status.next.is_none());
    assert_eq!(status.guest_checks_passed, Some(vec![1, 2, 3]));
    assert_eq!(status.jobs[1].elapsed_ms, Some(elapsed));
    for stage in 1..=3 {
        let path = f.settings.out_dir.join(format!(
            "stage{stage}/fixture.probe.core.1.linux.{arch}.squashfs"
        ));
        assert_eq!(file(&path, "generation"), format!("{stage}\n").as_bytes());
    }
    // A later independent run can dispense with Debian entirely, including
    // for its initial stage. Fresh stage 1 packages supersede seed copies.
    let mut next = f.settings.clone();
    next.unsigned_root = true;
    next.bootstrap = None;
    next.unsigned = vec![f.settings.out_dir.join("stage3")];
    next.out_dir = f.root.join("another");
    manifest.test_root(&next, 3).unwrap();
    assert!(
        manifest
            .test_root(&next, 1)
            .unwrap_err()
            .contains("self-host check")
    );
    assert!(!next.out_dir.exists());
    manifest.run(&next, 1, false).unwrap();
    manifest.run(&next, 1, true).unwrap();
    // In fixed mode the second package must see the original generation 3
    // even after generation 1's replacement has been saved and resumed.
    let pinned = Manifest::parse(&text.replace(r#"test "$n" = 1"#, r#"test "$n" = 3"#)).unwrap();
    let mut fixed = next.clone();
    fixed.fixed_seed = true;
    assert!(manifest.verify(&fixed, 1).unwrap_err().contains("seed"));
    fixed.out_dir = f.root.join("fixed");
    assert!(!pinned.run_batch(&fixed, 1, false, 2, Some(1)).unwrap());
    assert_eq!(pinned.verify_recorded(&fixed, 1).unwrap(), 2);
    fixed.fixed_seed = false;
    assert!(pinned.run(&fixed, 1, true).unwrap_err().contains("seed"));
    fixed.fixed_seed = true;
    pinned.run_with_jobs(&fixed, 2, true, 2).unwrap();
    let verified = pinned.verify_status(&fixed, 2, false).unwrap();
    assert!(verified.fixed_seed);
    assert_eq!(verified.guest_checks_passed, Some(vec![1, 2]));
    if arch == "amd64" {
        check_unsigned_providers(&mut f, next.clone());
    }
    let extra = next
        .out_dir
        .join(format!("stage1/untracked.linux.{arch}.squashfs"));
    fs::write(extra, "stale").unwrap();
    assert!(manifest.verify(&next, 1).unwrap_err().contains("untracked"));
    assert!(
        manifest
            .run(&next, 1, true)
            .unwrap_err()
            .contains("untracked")
    );
    let probe = f
        .settings
        .out_dir
        .join(format!("stage1/fixture.probe.core.1.linux.{arch}.squashfs"));
    fs::remove_file(&probe).unwrap();
    assert!(
        manifest
            .verify(&f.settings, 1)
            .unwrap_err()
            .contains("fixture.probe.core")
    );
    fs::write(probe, b"changed").unwrap();
    assert!(
        manifest
            .verify(&f.settings, 1)
            .unwrap_err()
            .contains("digest mismatch")
    );
    assert!(
        manifest
            .run(&f.settings, 3, true)
            .unwrap_err()
            .contains("digest mismatch")
    );
}

fn check_unsigned_providers(f: &mut Fixture, mut settings: Settings) {
    settings.out_dir = f.root.join("providers");
    let previous = std::mem::replace(&mut f.settings, settings);
    for name in ["tool", "extra"] {
        f.write(
            &format!("fixture/{name}/build.toml"),
            r#"
[[build]]
version = "*"
script = '''
mkdir -p "$D/pkg/main/$PKG.core.$PVRF"/{bin,include/shared/nested}
echo "$PV" > "$D/pkg/main/$PKG.core.$PVRF/bin/$PN"
echo "$PV" > "$D/pkg/main/$PKG.core.$PVRF/include/shared/nested/$PN"
'''
"#,
        );
    }
    let mut providers = Vec::new();
    for (pkg, v) in [("tool", "1.9"), ("tool", "1.10"), ("extra", "1")] {
        f.settings.version = Some(v.into());
        providers.extend(f.build(pkg).unwrap());
    }
    f.write("fixture/client/build.toml",r#"
[[build]]
version = "*"
script = '''
mkdir -p "$D/pkg/main/$PKG.core.$PVRF"
for path in /bin/tool /pkg/main/fixture.tool.core/bin/tool /pkg/main/fixture.tool.core.1.9/bin/tool /include/shared/nested/{tool,extra}; do
    read -r version < "$path"
    echo "$version" >> "$D/pkg/main/$PKG.core.$PVRF/report"
done
'''
"#);
    for _ in 0..2 {
        f.settings.unsigned.truncate(1);
        f.settings.unsigned.extend(providers.clone());
        assert_eq!(
            file(&f.one("client"), "report"),
            b"1.10\n1.10\n1.9\n1.10\n1\n"
        );
        providers.reverse();
    }
    f.settings = previous;
}

#[test]
#[ignore = "requires a cached Debian amd64 bootstrap"]
fn invalid_exports_preserve_the_previous_set() {
    let f = Fixture::new("rejected");
    let script = "fixture/demo/demo-1.sh";
    let core = "fixture.demo.core.1.linux.amd64.squashfs";
    let dev = "fixture.demo.dev.1.linux.amd64.squashfs";
    let out = &f.settings.out_dir;
    fs::create_dir_all(out).unwrap();
    fs::write(out.join(core), b"previous").unwrap();
    for (cmd, expected) in [
        (format!("touch /tmp/apkg/{core}"), "invalid SquashFS"),
        (
            format!("touch /tmp/apkg/{core}.linux.arm.squashfs"),
            "unexpected script output",
        ),
        (
            format!(
                "source ../../common/init.sh\nmkdir -p \"$D/pkg/main/${{core%.squashfs}}\"\nfinalize\nhead -c 96 /tmp/apkg/{core} >/tmp/apkg/{dev}"
            ),
            "invalid SquashFS",
        ),
    ] {
        f.write(script, &format!("set -e\ncore={core}\n{cmd}\n"));
        let err = f.build("demo").unwrap_err();
        assert!(err.contains(expected), "{err}");
        assert_eq!(fs::read(out.join(core)).unwrap(), b"previous");
        assert_eq!(fs::read_dir(out).unwrap().count(), 1);
    }
    fs::create_dir(out.join(dev)).unwrap();
    f.write("fixture/demo/build.toml", r#"
[versions]
list = ["1"]
[[build]]
version = "*"
script = 'mkdir -p "$D/pkg/main/$PKG."{core,dev}".$PVRF" && touch "$D/pkg/main/$PKG."{core,dev}".$PVRF/file"'
"#);
    let err = f.build("demo").unwrap_err();
    assert!(err.contains(dev), "{err}");
    assert_eq!(fs::read(out.join(core)).unwrap(), b"previous");
    assert_eq!(fs::read_dir(out).unwrap().count(), 2);
}

#[test]
#[ignore = "requires a cached Debian amd64 bootstrap"]
fn strict_staging_checks_foreign_content_and_ignores_empty_parents() {
    let mut f = Fixture::new("foreign");
    let recipe = "fixture/demo/build.toml";
    let head = "[versions]\nlist=['1']\n[[build]]\nversion='*'\n";
    let lost = "mkdir -p $D/usr/lib && touch $D/usr/lib/needed.so";
    f.settings.allow_empty = true;
    f.write(recipe, &format!("{head}script='{lost}'"));
    let err = f.build("demo").unwrap_err();
    assert!(err.contains("$D/usr/lib/needed.so"), "{err}");
    f.settings.allow_empty = false;
    f.settings.strict = true;
    // The glibc installer leaves both its RPC database and its temporary
    // loader cache in /etc. Report both in one run, even without organization.
    let unorganized = format!("{head}outputs=['dev']\noptions=['no_organize']\n");
    let stage = "dev=$D/pkg/main/$PKG.dev.$PVRF; mkdir -p $dev/etc $D/etc";
    f.write(
        recipe,
        &format!("{unorganized}script='{stage}; touch $D/etc/ld.so.cache $D/etc/rpc'"),
    );
    let err = f.build("demo").unwrap_err();
    assert!(err.contains("$D/etc/ld.so.cache, $D/etc/rpc"), "{err}");
    f.write(
        recipe,
        &format!("{unorganized}script='{stage}; touch $D/etc/lost-{{01..20}}'"),
    );
    let err = f.build("demo").unwrap_err();
    assert!(err.contains("more files omitted"), "{err}");
    assert_eq!(err.matches("$D/etc/lost-").count(), 16);
    let install = r#"
tree="$D/pkg/main/media-fonts.font-util.core.$PVRF"
mkdir -p "$tree/share/fonts" "$D/usr/lib"
echo sample > "$tree/share/fonts/sample.ttf"
"#;
    for (extra, expected) in [
        (lost, "$D/usr/lib/needed.so"),
        ("touch $tree/extra", "unexpected package output"),
    ] {
        f.write(
            recipe,
            &format!("{head}outputs=['fonts']\nscript='''{install}{extra}'''"),
        );
        let err = f.build("demo").unwrap_err();
        assert!(err.contains(expected), "{err}");
    }
    f.write(
        recipe,
        &format!("{head}outputs=['fonts']\nscript='''{install}'''"),
    );
    assert_eq!(file(&f.one("demo"), "sample.ttf"), b"sample\n");
}

#[test]
#[ignore = "requires a cached Debian amd64 bootstrap"]
fn converted_sources_and_imports_expand_before_invoking_helpers() {
    let f = Fixture::new("import");
    f.write(
        "common/init.sh",
        r#"
importpkg() { printf '%s\n' "$@" > "$WORKDIR/args"; }
"#,
    );
    let script = f.write(
        "fixture/demo/demo-20190410.sh",
        r#"
source "../../common/init.sh"
LLVM_VERSION=16
get https://example.org/${PV:0:4}/demo-$PV.tar.gz
importpkg sys-devel/lld:$LLVM_VERSION sys-devel/clang:${LLVM_VERSION}
cd "$S"
cp "$FILESDIR/Makefile" .
make
make install DESTDIR="$D"
finalize
"#,
    );
    f.write(
        "fixture/demo/files/Makefile",
        r#"
all:
	test -s args
install:
	mkdir -p "$(DESTDIR)/pkg/main/$(PKG).core.$(PVRF)"
	cp args "$(DESTDIR)/pkg/main/$(PKG).core.$(PVRF)/"
"#,
    );
    let pkg = Package::find(&f.repo, "demo").unwrap();
    convert::convert_package(&pkg).unwrap();
    let plan = apkg_build::inspect::plan(&f.repo, "demo", &f.settings).unwrap();
    assert!(
        plan.contains("https://example.org/2019/demo-20190410.tar.gz"),
        "{plan}"
    );
    assert!(plan.contains("Import   sys-devel/lld:16"), "{plan}");
    // Run the converted recipe without needing a network or archive.
    let body = fs::read_to_string(&script).unwrap();
    fs::write(
        &script,
        body.replace("get https://example.org/${PV:0:4}/demo-$PV.tar.gz", ""),
    )
    .unwrap();
    fs::remove_file(pkg.dir.join("build.toml")).unwrap();
    convert::convert_package(&pkg).unwrap();
    assert_eq!(
        file(&f.one("demo"), "args"),
        b"sys-devel/lld:16\nsys-devel/clang:16\n"
    );
}

#[test]
#[ignore = "requires a cached Debian amd64 bootstrap"]
fn partial_bootstrap_resumes_the_recorded_image_after_a_tag_moves() {
    use apkg_build::stages::Manifest;
    let mut f = Fixture::new("tag");
    let first = r#"
epoch=1
[[package]]
name='fixture/first'
version='1'
outputs=['core']
script='mkdir -p "$D$core" && echo first > "$D$core/probe"'
"#;
    let checkpoint = |s: &Settings| {
        let data = fs::read(s.out_dir.join("bootstrap.json")).unwrap();
        let state: serde_json::Value = serde_json::from_slice(&data).unwrap();
        state["image_digest"].as_str().unwrap().to_owned()
    };
    Manifest::parse(first)
        .unwrap()
        .run(&f.settings, 1, false)
        .unwrap();
    let digest = checkpoint(&f.settings);
    let cache = f.settings.cache_dir.join("images");
    let original = fs::read_link(&cache).unwrap();
    fs::remove_file(&cache).unwrap();
    fs::create_dir(&cache).unwrap();
    for name in ["blobs", "roots"] {
        symlink(original.join(name), cache.join(name)).unwrap();
    }
    let tag = "docker.io/library/debian:fixture";
    let key = hex::encode(Sha256::digest(format!("{tag} amd64")));
    let marker = cache.join(format!("{key}.digest"));
    fs::write(&marker, &digest).unwrap();
    f.settings.bootstrap = Some(tag.to_string());
    f.settings.out_dir = f.root.join("tagged");
    let partial = format!(
        r#"{first}
[[package]]
name='fixture/second'
version='1'
outputs=['core']
script='exit 7'
"#
    );
    let err = Manifest::parse(&partial)
        .unwrap()
        .run(&f.settings, 1, false)
        .unwrap_err();
    assert!(err.contains("fixture/second"), "{err}");
    assert_eq!(checkpoint(&f.settings), digest);
    fs::write(marker, format!("sha256:{}", "0".repeat(64))).unwrap();
    let fixed = partial.replace(
        "exit 7",
        "mkdir -p $D$core && cp /pkg/main/fixture.first.core/probe $D$core/",
    );
    Manifest::parse(&fixed)
        .unwrap()
        .run(&f.settings, 1, true)
        .unwrap();
    assert_eq!(checkpoint(&f.settings), digest);
}

#[test]
#[ignore = "requires a cached Debian amd64 bootstrap"]
fn helper_engines_emit_separate_runtime_packages() {
    let mut f = Fixture::new("runtimes");
    f.settings.strict = true;
    f.write(
        "common/init.sh",
        r#"
inherit() {
    test "$1" = "$ENGINE"
    PYTHON_VERSIONS=3.9.1
    PERL_VERSIONS=5.30.0
}
importpkg() { test "$1" = sys-libs/llvm-libunwind; }
emit() {
    local output="$D/pkg/main/$PKG.$1.$PVR.$2.$OS.$ARCH"
    mkdir -p "$output"
    printf '%s\n' "$2" "$3" > "$output/version"
}
pythonsetup() {
    test "$PYTHON_LATEST" = 3.13.1
    for v in $PYTHON_VERSIONS; do emit mod "py$v" "$1"; done
}
perlsetup() {
    for v in $PERL_VERSIONS; do
        emit mod "perl$v" "$1"
        emit doc "perl$v" "$1"
    done
}
"#,
    );
    for (engine, runtimes, outputs) in [
        ("python", ["py3.12.8", "py3.13.1"], vec!["mod"]),
        ("perl", ["perl5.38.2", "perl5.40.0"], vec!["mod", "doc"]),
    ] {
        let versions = runtimes.map(|r| r.trim_start_matches(char::is_alphabetic));
        f.write(
            "fixture/demo/build.toml",
            &format!(
                r#"
[versions]
list=["2"]
[[build]]
version="*"
engine="{engine}"
runtimes={versions:?}
arguments=["value $PV"]
env=["ENGINE={engine}"]
outputs={outputs:?}
archive_load=true
post_load='test -s /pkg/main/fixture.demo.mod/version'
"#
            ),
        );
        let paths = f.build("demo").unwrap();
        assert_eq!(paths.len(), outputs.len() * 2);
        for runtime in runtimes {
            for sub in &outputs {
                let name = format!("fixture.demo.{sub}.2.{runtime}.linux.amd64.squashfs");
                let path = f.settings.out_dir.join(name);
                assert!(paths.contains(&path), "{paths:?}");
                assert_eq!(
                    file(&path, "version"),
                    format!("{runtime}\nvalue 2\n").as_bytes()
                );
            }
        }
    }
}

#[test]
#[ignore = "requires a cached Debian amd64 bootstrap"]
fn organized_python_paths_use_one_platform_and_resolve_after_reload() {
    let mut f = Fixture::new("pythonpath");
    f.settings.strict = true;
    f.write(
        "fixture/demo/build.toml",
        r#"
[versions]
list=["1"]
[[build]]
version="*"
outputs=["core","libs","dev","mod"]
script='''
for minor in 3.12 3.13; do
    ln -s "dev-lang.python.core.$minor.1.linux.amd64" "/pkg/main/dev-lang.python.core.$minor"
    dir="$D/pkg/main/$PKG.core.$PVRF/lib64/python$minor"
    mkdir -p "$dir"
    echo "$minor" > "$dir/example.py"
done
'''
archive_load=true
post_load='''
for minor in 3.12 3.13; do
    test "$(cat /pkg/main/fixture.demo.libs/lib64/python$minor/example.py)" = "$minor"
done
'''
"#,
    );
    let paths = f.build("demo").unwrap();
    for minor in ["3.12", "3.13"] {
        let name = format!("fixture.demo.mod.1.py{minor}.1.linux.amd64.squashfs");
        let path = f.settings.out_dir.join(name);
        assert!(paths.contains(&path), "{paths:?}");
        assert_eq!(
            file(&path, &format!("lib/python{minor}/example.py")),
            format!("{minor}\n").as_bytes()
        );
    }
}

#[test]
#[ignore = "requires a cached Debian amd64 bootstrap"]
fn checkout_changes_span_hooks_but_never_escape_a_build() {
    let f = Fixture::new("overlay");
    let original = f.write("fixture/demo/files/original", "unchanged\n");
    f.write(
        "fixture/demo/build.toml",
        r#"
[versions]
list=["1"]
[[build]]
version="*"
prepare='''
test -e "$FILESDIR/original"
test ! -e "$BASEDIR/generated"
rm "$FILESDIR/original"
echo prepared > "$BASEDIR/generated"
'''
compile_pre='echo compiled >> "$BASEDIR/generated"'
script='''
test ! -e "$FILESDIR/original"
mkdir -p "$D/pkg/main/$PKG.core.$PVRF"
cp "$BASEDIR/generated" "$D/pkg/main/$PKG.core.$PVRF/result"
'''
"#,
    );
    for _ in 0..2 {
        assert_eq!(file(&f.one("demo"), "result"), b"prepared\ncompiled\n");
        assert_eq!(fs::read_to_string(&original).unwrap(), "unchanged\n");
        assert!(!f.repo.join("fixture/demo/generated").exists());
    }
}
