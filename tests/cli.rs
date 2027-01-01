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

impl Fixture {
    fn write(&self, name: &str, contents: impl AsRef<[u8]>) -> PathBuf {
        let path = self.0.join("recipes/demo/pkg").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    fn run(&self, args: &[&str], code: i32) -> (String, String) {
        let output = self.cli().args(args).output().unwrap();
        let err = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(code), "{args:?}: {err}");
        (String::from_utf8(output.stdout).unwrap(), err)
    }
}

#[test]
fn local_archive_inspection_reports_missing_and_invalid_inputs() {
    let f = Fixture::new();
    let dir = f.0.to_str().unwrap();
    let args = ["archive", dir, "--list", "--verify", "--json"];
    assert!(f.run(&args, 1).1.contains("no .squashfs files"));
    fs::write(f.0.join("invalid.squashfs"), "invalid").unwrap();
    let (out, err) = f.run(&args, 1);
    assert!(err.contains("invalid.squashfs"), "{err}");
    assert!(out.is_empty());
    fs::write(f.0.join("a.squashfs"), "a").unwrap();
    let (out, err) = f.run(&["archive", dir, "--verify", "-j4", "--json"], 1);
    assert!(out.is_empty() && err.contains("a.squashfs"), "{err}");
    for jobs in ["-j0", "-j17"] {
        f.run(&["archive", dir, jobs], 2);
    }
    assert!(!f.0.join("recipes").exists());
}

#[test]
fn compare_reports_payload_metadata_and_links_across_package_directories() {
    use fstool::block::FileBackend;
    use fstool::fs::{
        FileSource,
        squashfs::{EntryMeta, Squashfs, Xattr},
    };

    let f = Fixture::new();
    let old = f.0.join("old");
    let new = f.0.join("new");
    for (dir, changed) in [(&old, false), (&new, true)] {
        fs::create_dir(dir).unwrap();
        let mut dev = FileBackend::create(dir.join("a.squashfs"), 65536).unwrap();
        let mut image = Squashfs::format(&mut dev, &Default::default()).unwrap();
        let mut file = |path: &str, value: u8, mode| {
            image
                .create_file(
                    &mut dev,
                    path,
                    FileSource::Reader {
                        reader: Box::new(std::io::Cursor::new([value])),
                        len: 1,
                    },
                    EntryMeta {
                        mode,
                        mtime: if changed { 2 } else { 1 },
                        ..Default::default()
                    },
                    vec![Xattr {
                        key: "user.test".into(),
                        value: vec![value],
                    }],
                )
                .unwrap();
        };
        file(
            "/data",
            u8::from(changed),
            if changed { 0o755 } else { 0o644 },
        );
        file("/first", 0, 0o644);
        if changed {
            file("/second", 0, 0o644);
        } else {
            image
                .create_hardlink(&mut dev, "/first", "/second")
                .unwrap();
        }
        image.flush(&mut dev).unwrap();
    }
    let a = old.join("a.squashfs");
    let b = new.join("a.squashfs");
    let (out, _) = f.run(&["compare", a.to_str().unwrap(), b.to_str().unwrap()], 3);
    assert!(out.contains("mtime, content, xattrs  /data"), "{out}");
    f.run(&["compare", a.to_str().unwrap(), a.to_str().unwrap()], 0);
    let copy = new.join("extra.squashfs");
    fs::copy(&a, &copy).unwrap();
    let same = apkg_build::archive::compare(&a, &copy, false, 1).unwrap();
    let pair = &same[0];
    assert!(pair.byte_identical && pair.equivalent && pair.changes.is_empty());
    let (left, right) = (pair.before.as_ref().unwrap(), pair.after.as_ref().unwrap());
    assert_eq!((&left.path, &right.path), (&a, &copy));
    assert!(left.verified && right.verified);
    assert_eq!(left.sha256, right.sha256);
    assert!(left.entries.is_none() && right.entries.is_none());
    let (out, _) = f.run(
        &[
            "compare",
            old.to_str().unwrap(),
            new.to_str().unwrap(),
            "-j2",
            "--ignore-mtime",
            "--json",
        ],
        3,
    );
    let reports: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        reports[0]["changes"],
        serde_json::json!([
            {"path": "/data", "fields": ["mode","content","xattrs"]},
            {"path": "/second", "fields": ["hardlink"]}
        ])
    );
    assert_eq!(reports[1]["equivalent"], false);
    assert!(reports[1]["before"].is_null());
    assert!(reports[1]["after"]["verified"].as_bool().unwrap());
    let save = |dir: &std::path::Path, file: &str| {
        let args = [
            "archive",
            dir.to_str().unwrap(),
            "--list",
            "--verify",
            "--json",
        ];
        let path = f.0.join(file);
        fs::write(&path, f.run(&args, 0).0).unwrap();
        path
    };
    let baseline = save(&old, "old.json");
    let latest = save(&new, "new.json");
    let baseline = baseline.to_str().unwrap();
    let latest = latest.to_str().unwrap();
    for (x, y, mode) in [
        (baseline, new.to_str().unwrap(), "--before-json"),
        (old.to_str().unwrap(), latest, "--after-json"),
    ] {
        assert_eq!(
            f.run(&["compare", x, y, mode, "--ignore-mtime", "--json"], 3)
                .0,
            out
        );
    }
    // Changing only the padding changes the archive digest, not the tree.
    fs::OpenOptions::new()
        .write(true)
        .open(&copy)
        .unwrap()
        .set_len(65537)
        .unwrap();
    let mut exact = vec!["compare", a.to_str().unwrap(), copy.to_str().unwrap()];
    assert!(f.run(&exact, 0).0.contains("equivalent"));
    exact.push("--require-identical");
    f.run(&exact, 3);
    f.run(
        &[
            "compare",
            "--require-identical",
            baseline,
            old.to_str().unwrap(),
            "--before-json",
        ],
        0,
    );
    assert!(!f.0.join("recipes").exists());
    fs::write(&b, "bad").unwrap();
    let (out, err) = f.run(
        &[
            "compare",
            old.to_str().unwrap(),
            new.to_str().unwrap(),
            "--json",
        ],
        1,
    );
    assert!(out.is_empty() && err.contains("a.squashfs"), "{err}");
    fs::remove_file(a).unwrap();
    let saved = [
        "compare",
        baseline,
        latest,
        "--before-json",
        "--after-json",
        "--ignore-mtime",
        "--json",
    ];
    let from_disk: serde_json::Value = serde_json::from_str(&f.run(&saved, 3).0).unwrap();
    assert_eq!(from_disk, reports);
    let data: serde_json::Value = serde_json::from_slice(&fs::read(baseline).unwrap()).unwrap();
    for key in [
        "verified",
        "entries",
        "sha256",
        "order",
        "duplicate",
        "hash",
    ] {
        let mut bad = data.clone();
        match key {
            "verified" => bad[0][key] = false.into(),
            "entries" => bad[0][key] = serde_json::Value::Null,
            "sha256" => bad[0][key] = "broken".into(),
            "order" => bad[0]["entries"].as_array_mut().unwrap().swap(1, 2),
            "duplicate" => bad.as_array_mut().unwrap().push(data[0].clone()),
            "hash" => bad[0]["entries"][1]["sha256"] = serde_json::Value::Null,
            _ => unreachable!(),
        }
        fs::write(baseline, bad.to_string()).unwrap();
        assert!(f.run(&saved, 1).0.is_empty(), "{key}");
    }
}

#[test]
fn runtime_lists_are_validated_and_visible_in_both_plans_and_checks() {
    let f = Fixture::new();
    let rule = "[versions]\nlist=['1']\n[[build]]\nversion='*'\n";
    for (fields, error) in [
        ("engine='auto'\nruntimes=['3.12.8']", "explicit"),
        ("engine='python'\nruntimes=['3.12.8']", "mod in outputs"),
        (
            "engine='python'\noutputs=['mod']\nruntimes=['ARCH:386?3.12.8']",
            "no runtimes selected",
        ),
        (
            "engine='python'\noutputs=['mod']\nruntimes=['3.2.1','3.2.1']",
            "duplicate runtime",
        ),
        (
            "engine='perl'\noutputs=['mod']\nruntimes=['5.40']",
            "invalid runtime",
        ),
        (
            "engine='python'\noutputs=['mod']\nruntimes=['3.12.0 $PV']",
            "invalid runtime",
        ),
    ] {
        f.write("build.toml", format!("{rule}{fields}"));
        let msg = f.run(&["check", "pkg"], 1).1;
        assert!(msg.contains(error), "{msg}");
    }
    f.write(
        "build.toml",
        format!("{rule}engine='python'\noutputs=['mod']\nruntimes=['3.11.8', '3.12.8']"),
    );
    for command in ["check", "plan"] {
        let out = f.run(&[command, "--strict", "--json", "pkg"], 0).0;
        let data: serde_json::Value = serde_json::from_str(&out).unwrap();
        let report = if command == "check" { &data[0] } else { &data };
        assert_eq!(report["runtimes"], serde_json::json!(["3.11.8", "3.12.8"]));
    }
    let plan = f.run(&["plan", "pkg"], 0).0;
    assert!(
        plan.contains("PYTHON_VERSIONS=") && plan.contains("PYTHON_LATEST="),
        "{plan}"
    );
}

#[test]
fn closed_pipes_do_not_panic_or_mask_other_output_errors() {
    let f = Fixture::new();
    f.write(
        "build.toml",
        format!(
            "[versions]\nlist=['1']\n[[build]]\nversion='*'\nscript=['{}']\n",
            "x".repeat(128 << 10)
        ),
    );
    for cmd in [
        ["bootstrap", "--dry-run", "--offline"],
        ["plan", "pkg", "--json"],
    ] {
        let (read, write) = std::io::pipe().unwrap();
        drop(read);
        let output = f.cli().args(cmd).stdout(write).output().unwrap();
        assert!(
            output.status.success(),
            "{cmd:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if let Ok(full) = fs::OpenOptions::new().write(true).open("/dev/full") {
            let output = f.cli().args(cmd).stdout(full).output().unwrap();
            assert_eq!(output.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&output.stderr).contains("stdout"));
        }
    }
    let (read, write) = std::io::pipe().unwrap();
    drop(read);
    let failure = f
        .cli()
        .args(["check", "missing"])
        .stderr(write)
        .output()
        .unwrap();
    assert_eq!(failure.status.code(), Some(1));
}

#[test]
fn offline_preparation_needs_only_the_seed_cache() {
    let f = Fixture::new();
    let args = [
        "bootstrap",
        "--arch",
        "amd64",
        "--prepare-only",
        "--offline",
        "--json",
        "--bootstrap-pkg",
        "jq",
    ];
    let (out, err) = f.run(&args, 1);
    assert!(out.is_empty() && err.contains("--offline"), "{err}");
    for mode in [
        "--dry-run",
        "--status",
        "--verify-only",
        "--resume",
        "--fetch-only",
    ] {
        f.run(&["bootstrap", "--prepare-only", mode], 2);
    }
    f.run(
        &[
            "bootstrap",
            "--prepare-only",
            "--unsigned-root",
            "--unsigned",
            "seed",
        ],
        2,
    );
    f.run(
        &[
            "bootstrap",
            "--bootstrap-pkg",
            "jq",
            "--unsigned-root",
            "--unsigned",
            "seed",
        ],
        2,
    );
    assert!(!f.0.join("recipes").exists());
    assert!(!f.0.join("disks").exists());
}

#[test]
fn bootstrap_inspection_never_starts_a_run() {
    let f = Fixture::new();
    let root = f.0.join("workspace");
    f.run(&["bootstrap", "--max-builds", "0"], 2);
    f.run(&["bootstrap", "--allow-partial"], 2);
    f.run(&["bootstrap", "--fixed-seed", "--dry-run"], 2);
    let args = [
        "bootstrap",
        "--unsigned-root",
        "--unsigned",
        "seed",
        "--fixed-seed",
    ];
    let (out, _) = f.run(&[&args[..], &["--dry-run", "--json"]].concat(), 0);
    let plan: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(plan["stages"][0]["root"], "fixed unsigned seed");
    assert_eq!(plan["stages"][1]["root"], "stage1 unsigned packages only");
    assert_eq!(plan["stages"][0]["offline"], false);
    f.run(&[&args[..], &["--fetch-only"]].concat(), 2);
    f.run(&["bootstrap", "--watch"], 2);
    for interval in ["0", "3601"] {
        f.run(&["bootstrap", "--status", "--watch", interval], 2);
    }
    for mode in ["--status", "--verify-only", "--dry-run", "--fetch-only"] {
        f.run(&["bootstrap", mode, "--max-builds", "1"], 2);
    }
    for option in ["--status", "--verify-only"] {
        let (_, err) = f.run(
            &["bootstrap", "--out-dir", root.to_str().unwrap(), option],
            1,
        );
        assert!(err.contains("workspace"), "{err}");
        assert!(!root.exists());
        for other in ["--dry-run", "--resume", "--fetch-only"] {
            f.run(&["bootstrap", option, other], 2);
        }
    }
    f.run(&["bootstrap", "--json"], 2);
    f.run(&["bootstrap", "--status", "--verify-only"], 2);
    f.run(&["bootstrap", "--status", "--through", "1"], 2);
    for count in ["0", "17"] {
        f.run(&["bootstrap", "--package-jobs", count], 2);
    }
    for mode in ["--status", "--verify-only", "--fetch-only"] {
        f.run(&["bootstrap", "--package-jobs", "2", mode], 2);
    }
    f.run(&["bootstrap", "--test-root", "1"], 2);
    for option in [
        "--dry-run",
        "--verify-only",
        "--resume",
        "--status",
        "--fetch-only",
    ] {
        f.run(
            &[
                "bootstrap",
                "--test-root",
                "1",
                "--unsigned",
                "test",
                option,
            ],
            2,
        );
    }
}

#[test]
fn bootstrap_watch_observes_the_last_save_before_the_writer_exits() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let f = Fixture::new();
    let path = f.0.join("bootstrap.json");
    fs::write(&path, r#"{"identity":"test","completed":[]}"#).unwrap();
    let args = [
        "bootstrap",
        "--out-dir",
        f.0.to_str().unwrap(),
        "--status",
        "--watch",
    ];
    let (out, _) = f.run(&args, 0);
    assert!(out.contains("stopped  0/90 package jobs"), "{out}");
    let writer = fs::File::open(&f.0).unwrap();
    writer.lock().unwrap();
    let mut child = f
        .cli()
        .args(args)
        .args(["1", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut next =
        || serde_json::from_str::<serde_json::Value>(&lines.next().unwrap().unwrap()).unwrap();
    let first = next();
    assert_eq!(first["writer_active"], true);
    assert_eq!(first["image_digest"], serde_json::Value::Null);
    let tmp = f.0.join("new-state");
    fs::write(
        &tmp,
        r#"{"identity":"test","completed":[],"image_digest":"pinned"}"#,
    )
    .unwrap();
    fs::rename(tmp, &path).unwrap();
    drop(writer);
    let mut last = next();
    if last["writer_active"] == true {
        assert_eq!(last["image_digest"], "pinned");
        last = next();
    }
    assert_eq!(last["writer_active"], false);
    assert_eq!(last["image_digest"], "pinned");
    assert_eq!(last["archives_verified"], false);
    assert!(lines.next().is_none());
    assert!(child.wait().unwrap().success());
}

#[test]
fn local_commands_need_no_clone_and_flags_are_checked_before_setup() {
    let f = Fixture::new();
    for cmd in ["check", "plan", "convert", "migrate"] {
        let mut args = vec![cmd, "demo/pkg"];
        if matches!(cmd, "convert" | "migrate") {
            args.push("--dry-run");
        }
        assert!(f.run(&args, 1).1.contains("no local recipes"));
    }
    for flags in [
        ["--script", "--strict"],
        ["--strict", "--allow-empty"],
        ["--upload-sources", "--offline"],
        ["--upload-sources", "--script"],
        ["--disk-size", "0"],
    ] {
        f.run(&["build", "demo/pkg", flags[0], flags[1]], 2);
    }
    assert!(!f.0.join("recipes").exists());
}

#[test]
fn check_and_plan_share_the_selected_recipe_and_strict_checks() {
    let f = Fixture::new();
    let recipe = r#"
[versions]
list = ["2", "1"]
[[build]]
version = "*"
engine = "make"
source = ["https://example.invalid/$P.tar.gz"]
"#;
    f.write("build.toml", recipe);
    let args = ["check", "demo/pkg", "--strict"];
    assert!(f.run(&args, 1).1.contains("declared outputs"));
    f.write(
        "build.toml",
        format!("{recipe}outputs=['core','ARCH:amd64?dev']"),
    );
    assert!(f.run(&args, 1).1.contains("recorded SHA-256"));
    assert!(
        f.run(&["build", "--offline", "--strict", "pkg"], 1)
            .1
            .contains("recorded SHA-256")
    );
    f.write(
        "metadata.toml",
        format!(
            "[files.'pkg-2.tar.gz']\nsize=9\nhashes.sha256='{}'\n",
            "1".repeat(64)
        ),
    );
    f.run(&args, 0);
    let plan = f
        .run(
            &["plan", "--arch", "x86_64", "--strict", "--bootstrap", "pkg"],
            0,
        )
        .0;
    for expected in [
        "linux.amd64",
        "Version  2",
        "Outputs  core dev",
        "pkg-2.tar.gz",
        "9 bytes",
    ] {
        assert!(plan.contains(expected), "{expected}: {plan}");
    }
    f.run(&["check", "--script", "pkg"], 1);
    f.run(&["plan", "--bootstrap", "--arch", "i686", "pkg"], 0);
    f.run(&["plan", "--arch", "arm", "pkg"], 1);
    f.run(&["plan", "--bootstrap", "--arch", "arm", "pkg"], 0);
    assert!(!f.0.join("cache").exists());
    assert!(!f.0.join("disks").exists());
    assert!(!f.0.join("out").exists());
}

#[test]
fn previews_and_review_copies_keep_the_originals() {
    let f = Fixture::new();
    let yaml = f.write(
        "build.yaml",
        "versions: { list: [1.10] }\nbuild:\n  - version: 1.10\n    engine: make\n",
    );
    f.write("pkg-1.sh", "echo demo\n");
    f.run(&["convert", "pkg", "--force"], 1);
    let toml = f.write("build.toml", "# hand written\n");
    let (preview, warnings) = f.run(&["migrate", "pkg", "--dry-run"], 0);
    assert!(preview.contains("\"1.10\""), "{preview}");
    assert!(warnings.contains("build.toml"));
    f.run(&["migrate", "pkg"], 1);
    f.run(&["convert", "pkg"], 1);
    let out = f.0.join("review");
    let review = out.to_str().unwrap();
    f.run(&["migrate", "--out-dir", review, "--dry-run"], 0);
    assert!(!out.exists());
    f.run(&["migrate", "--out-dir", review], 0);
    let dest = out.join("demo/pkg/build.toml");
    assert!(fs::read_to_string(&dest).unwrap().contains("\"1.10\""));
    f.run(&["convert", "pkg", "--out-dir", review], 1);
    f.run(&["convert", "pkg", "--out-dir", review, "--force"], 0);
    assert!(!fs::read_to_string(dest).unwrap().contains("\"1.10\""));
    assert!(yaml.exists());
    assert_eq!(fs::read_to_string(&toml).unwrap(), "# hand written\n");
    f.run(&["migrate", "pkg", "--force"], 0);
    assert!(fs::read_to_string(toml).unwrap().contains("\"1.10\""));
    assert!(!yaml.exists());
}

#[test]
fn bulk_errors_and_unsupported_hash_refresh_return_failure() {
    let f = Fixture::new();
    f.write("pkg-1.sh", [0xff]);
    f.run(&["convert"], 1);
    f.run(&["refresh-hashes", "pkg"], 1);
    f.write("build.yaml", "unknown: key");
    f.run(&["migrate"], 1);
    f.write("build.toml", "[versions]\nlist=['1']\n[[build]]\nversion='*'\nsource=['git+https://example.invalid/repo#v1']");
    assert!(
        f.run(&["refresh-hashes", "pkg"], 1)
            .1
            .contains("Git checkouts")
    );
    assert!(!f.0.join("disks").exists());
}

#[test]
fn missing_upstream_versions_are_reported_as_unknown() {
    let f = Fixture::new();
    f.write("pkg-1.sh", "");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let cache = serde_json::json!({"entries":{"pkg":{"newest":"","timestamp":now}}});
    fs::write(f.0.join("recipes/.repology_cache.json"), cache.to_string()).unwrap();
    let report = f.run(&["outdated", "demo/pkg"], 0).0;
    assert!(report.contains("upstream versions are unknown"), "{report}");
    assert!(!report.contains("All packages are up to date!"));
}

#[test]
fn target_information_and_plans_share_the_selected_abi() {
    let f = Fixture::new();
    let targets: serde_json::Value =
        serde_json::from_str(&f.run(&["targets", "--json"], 0).0).unwrap();
    assert_eq!(
        targets.as_array().unwrap().len(),
        apkg_build::architectures().count()
    );
    let i386: serde_json::Value =
        serde_json::from_str(&f.run(&["targets", "--arch", "i686", "--json"], 0).0).unwrap();
    assert_eq!(i386[0]["bits"], 32);
    assert_eq!(i386[0]["platform"], "linux.386");
    assert_eq!(i386[0]["seed_platform"], "linux/amd64");
    let plan: serde_json::Value = serde_json::from_str(
        &f.run(
            &[
                "bootstrap",
                "--dry-run",
                "--json",
                "--arch",
                "386",
                "--through",
                "2",
            ],
            0,
        )
        .0,
    )
    .unwrap();
    assert_eq!(plan["target"], i386[0]);
    assert_eq!(plan["stages"][0]["offline"], false);
    assert_eq!(plan["stages"][1]["offline"], true);
    assert_eq!(plan["stages"].as_array().unwrap().len(), 2);
    assert_eq!(
        plan["total_jobs"],
        plan["packages"].as_array().unwrap().len() * 2
    );
    assert_eq!(plan["packages"][0]["package"], "sys-libs/zlib");
    let bytes: u64 = plan["packages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|p| p["sources"].as_array().unwrap())
        .map(|s| s["size"].as_u64().unwrap())
        .sum();
    assert!(bytes > 0);
    assert_eq!(plan["source_bytes"], bytes);
    assert_eq!(plan["unique_source_bytes"], bytes);
    assert_eq!(plan["unique_sources"], 39);
    f.run(&["targets", "--arch", "unknown"], 1);
    assert!(!f.0.join("recipes").exists() && !f.0.join("cache").exists());
}

#[test]
fn bootstrap_preview_and_validation_need_no_checkout() {
    let f = Fixture::new();
    let (plan, _) = f.run(
        &["bootstrap", "--dry-run", "--offline", "--arch", "amd64"],
        0,
    );
    assert!(plan.contains("stage1  docker.io/library/debian"));
    assert!(plan.contains("stage2  stage1 unsigned packages only"));
    assert!(plan.contains("stage3  stage2 unsigned packages only"));
    for package in [
        "sys-libs/zlib",
        "sys-libs/glibc",
        "sys-devel/gcc",
        "sys-fs/squashfs-tools",
    ] {
        assert_eq!(plan.matches(package).count(), 3);
    }
    let (plan, _) = f.run(
        &[
            "bootstrap",
            "--dry-run",
            "--through",
            "1",
            "--unsigned-root",
            "--unsigned",
            "seed",
        ],
        0,
    );
    assert!(plan.contains("stage1  unsigned packages only"));
    assert!(!plan.contains("stage2") && !plan.contains("debian"));
    for (arch, canonical) in [
        ("amd64", "amd64"),
        ("arm", "arm"),
        ("armhf", "arm"),
        ("armv7l", "arm"),
        ("armv6", "armv6"),
        ("aarch64", "arm64"),
        ("i686", "386"),
    ] {
        for seed in [false, true] {
            let mut args = vec!["bootstrap", "--dry-run", "--arch", arch];
            if seed {
                args.extend(["--unsigned-root", "--unsigned", "seed"]);
            }
            let (result, _) = f.run(&args, 0);
            assert!(result.starts_with(&format!("{canonical}, ")), "{result}");
            assert_eq!(result.matches("sys-devel/gcc ").count(), 3);
            assert_eq!(result.contains("debian"), !seed);
        }
    }
    assert!(
        f.run(&["bootstrap", "--dry-run", "--arch", "unknown"], 1)
            .1
            .contains("unsupported arch")
    );
    for args in [
        &["bootstrap", "--through", "4"][..],
        &["bootstrap", "--unsigned-root"],
        &[
            "bootstrap",
            "--image",
            "alpine",
            "--unsigned-root",
            "--unsigned",
            "dir",
        ],
        &["bootstrap", "--fetch-only", "--resume"],
        &["shell", "--unsigned-root"],
        &[
            "build",
            "demo/test",
            "--unsigned-root",
            "--unsigned",
            "dir",
            "--bootstrap",
        ],
    ] {
        f.run(args, 2);
    }
    assert!(fs::read_dir(&f.0).unwrap().next().is_none());
}

#[test]
fn bootstrap_verifies_distfiles_without_a_seed() {
    let f = Fixture::new();
    let manifest = f.0.join("fixture.toml");
    let archive = f.0.join("archive");
    let good = r#"
epoch = 0
[[package]]
name = "demo/test"
version = "1"
source = "https://example.invalid/something -> archive"
size = 3
sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
outputs = ["core"]
script = "exit 1"
"#;
    let args = [
        "bootstrap",
        "--manifest",
        manifest.to_str().unwrap(),
        "--fetch-only",
        "--offline",
        "--distfiles",
        f.0.to_str().unwrap(),
    ];
    fs::write(&manifest, good).unwrap();
    fs::write(&archive, "abc").unwrap();
    f.run(&args, 0);
    let mut arm = args.to_vec();
    arm.extend(["--arch", "arm"]);
    f.run(&arm, 0);
    let export = f.0.join("transfer");
    let mut copy = arm.clone();
    copy.extend(["--json", "--export-dir", export.to_str().unwrap()]);
    let result: serde_json::Value = serde_json::from_str(&f.run(&copy, 0).0).unwrap();
    assert_eq!(result[0]["path"], export.join("archive").to_str().unwrap());
    assert_eq!(fs::read(export.join("archive")).unwrap(), b"abc");
    f.run(&copy, 0);
    f.run(&["bootstrap", "--export-dir", export.to_str().unwrap()], 2);
    let repeated = format!(
        "{good}[[package]]\n{}",
        good.split_once("[[package]]")
            .unwrap()
            .1
            .replace("demo/test", "demo/second")
    );
    fs::write(&manifest, &repeated).unwrap();
    let preview = [
        "bootstrap",
        "--manifest",
        manifest.to_str().unwrap(),
        "--dry-run",
        "--json",
    ];
    let plan: serde_json::Value = serde_json::from_str(&f.run(&preview, 0).0).unwrap();
    assert_eq!(plan["source_bytes"], 6);
    assert_eq!(plan["unique_source_bytes"], 3);
    assert_eq!(plan["unique_sources"], 1);
    for jobs in ["-j1", "-j4"] {
        let mut args = copy.clone();
        args.push(jobs);
        let (out, err) = f.run(&args, 0);
        let reports: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(reports, serde_json::json!([result[0], result[0]]));
        assert_eq!(err.matches("Checking archive").count(), 1);
    }
    // No aliasing of different inputs or metadata, even under the same filename.
    for change in [
        repeated.replacen("something", "other", 1),
        repeated.replacen("size = 3", "size = 4", 1),
        repeated.replacen("ba7816", "000000", 1),
        repeated.replacen(" -> archive", " -> other", 1),
    ] {
        fs::write(&manifest, change).unwrap();
        let plan: serde_json::Value = serde_json::from_str(&f.run(&preview, 0).0).unwrap();
        assert_eq!(plan["unique_sources"], 2);
    }
    fs::write(&manifest, repeated).unwrap();
    fs::write(&archive, "xyz").unwrap();
    let err = f.run(&args, 1).1;
    assert!(err.find("demo/test").unwrap() < err.find("demo/second").unwrap());
    assert_eq!(err.matches("sha256 mismatch").count(), 2);
    fs::write(&manifest, good).unwrap();
    assert_eq!(fs::read(export.join("archive")).unwrap(), b"abc");
    assert!(f.run(&args, 1).1.contains("sha256 mismatch"));
    for bad in [
        good.replace("https://", "http://"),
        good.replace("demo/test", "demo/.."),
        good.replace("demo/test", "demo/test/invalid"),
        good.replace("ba7816", "bad"),
        good.replace("size = 3", ""),
        good.replace("outputs", "typo"),
        good.replace(" -> archive", " -> ../archive"),
        format!(
            "{good}[[package]]\n{}",
            good.split_once("[[package]]").unwrap().1
        ),
    ] {
        fs::write(&manifest, bad).unwrap();
        let (_, err) = f.run(&args, 1);
        assert!(!err.contains("sha256 mismatch"), "{err}");
    }
    assert!(!f.0.join("recipes").exists());
    assert!(!f.0.join("disks").exists());
}

#[test]
fn new_port_uses_its_own_namespace_without_a_database() {
    let f = Fixture::new();
    let port = f.0.join("arm-local.toml");
    fs::write(
        &port,
        "name='arm-local'\nabi='armhf'\nchost='armv7a-local-linux-gnueabihf'",
    )
    .unwrap();
    let path = port.to_str().unwrap();
    let targets: serde_json::Value =
        serde_json::from_str(&f.run(&["targets", "--port", path, "--json"], 0).0).unwrap();
    assert_eq!(targets[0]["name"], "arm-local");
    assert_eq!(targets[0]["abi"], "arm");
    assert_eq!(targets[0]["seed_platform"], "linux/arm/v7");
    assert_eq!(targets[0]["aliases"], serde_json::json!([]));
    let (plan, _) = f.run(&["bootstrap", "--port", path, "--dry-run"], 0);
    assert!(plan.starts_with("arm-local, "));
    assert!(plan.contains("ABI arm (32 bit), compiler armv7a-local-linux-gnueabihf"));
    assert!(!f.0.join("cache").exists());
    f.run(
        &["bootstrap", "--arch", "amd64", "--port", path, "--dry-run"],
        2,
    );
    let out = f.0.join("workspace");
    let wrong = f.0.join("sys-libs.glibc.core.1.linux.arm.squashfs");
    fs::write(&wrong, "wrong arch").unwrap();
    let (_, err) = f.run(
        &[
            "bootstrap",
            "--offline",
            "--port",
            path,
            "--unsigned-root",
            "--unsigned",
            wrong.to_str().unwrap(),
            "--out-dir",
            out.to_str().unwrap(),
        ],
        1,
    );
    assert!(
        err.contains("no unsigned seed packages for linux.arm-local"),
        "{err}"
    );
    assert!(!out.join("bootstrap.json").exists());
    for bad in [
        "name='armhf'\nabi='amd64'",
        "name='../escape'\nabi='arm'",
        "name='custom'\nabi='unknown'",
        "name='custom'\nabi='arm'\nchost='bad/name'",
        "name='custom'\nabi='arm'\ngcc_options=['--prefix=/other']",
    ] {
        fs::write(&port, bad).unwrap();
        f.run(&["bootstrap", "--port", path, "--dry-run"], 2);
    }
}

#[test]
fn extended_profile_reuses_the_base_pins_and_exports_individual_tools() {
    let f = Fixture::new();
    let text = f.run(&["bootstrap", "export", "--extended"], 0).0;
    let profile: toml::Value = toml::from_str(&text).unwrap();
    let base: toml::Value = toml::from_str(apkg_build::stages::BASE).unwrap();
    assert_eq!(profile["epoch"], base["epoch"]);
    let check = profile["verify"].as_str().unwrap();
    assert!(check.starts_with(base["verify"].as_str().unwrap()));
    for tool in ["msgfmt", "makeinfo", "import _crypt"] {
        assert!(check.contains(tool));
    }
    let mut entries = profile["package"].as_array().unwrap().clone();
    let py = entries
        .iter()
        .position(|p| p["name"].as_str() == Some("dev-lang/python"))
        .unwrap();
    let tools = [
        "sys-libs/libxcrypt",
        "sys-apps/texinfo",
        "sys-devel/gettext",
    ];
    let extra = entries.drain(py - 3..py).collect::<Vec<_>>();
    for (p, name) in extra.iter().zip(tools) {
        assert_eq!(p["name"].as_str(), Some(name));
    }
    let original = base["package"].as_array().unwrap();
    let python = entries[py - 3]["script"].as_str().unwrap();
    assert!(python.contains("import _crypt, zlib"));
    assert!(python.contains("$zdev/include/zlib.h"));
    entries[py - 3]["script"] = original[py - 3]["script"].clone();
    let gcc = entries
        .iter()
        .position(|p| p["name"].as_str() == Some("sys-devel/gcc"))
        .unwrap();
    let post_install = entries[gcc]["script"]
        .as_str()
        .unwrap()
        .strip_prefix(original[gcc]["script"].as_str().unwrap())
        .unwrap();
    assert!(post_install.contains("install-info"));
    assert!(post_install.contains(r#"for manual in "$info"/*.info"#));
    assert!(check.contains("GCC Info menu missing"));
    entries[gcc]["script"] = original[gcc]["script"].clone();
    assert_eq!(&entries, original);
    let mut args = vec!["bootstrap", "export", "--extended"];
    args.extend(tools);
    let part: toml::Value = toml::from_str(&f.run(&args, 0).0).unwrap();
    assert_eq!(part["package"].as_array().unwrap(), &extra);
    assert_eq!(part["verify"].as_str(), Some(""));
    for args in [
        ["bootstrap", "--manifest", "unused", "export", "--extended"],
        ["bootstrap", "export", "--manifest", "unused", "--extended"],
    ] {
        assert!(
            f.run(&args, 1)
                .1
                .contains("--extended cannot be combined with --manifest")
        );
    }
}

#[test]
fn export_keeps_the_order_and_pins_without_a_checkout() {
    let f = Fixture::new();
    let output = f.0.join("part.toml");
    let file = output.to_str().unwrap();
    assert_eq!(
        f.run(&["bootstrap", "export"], 0).0,
        apkg_build::stages::BASE
    );
    f.run(
        &[
            "bootstrap",
            "export",
            "app-shells/bash",
            "sys-libs/zlib",
            "-o",
            file,
        ],
        0,
    );
    let original = fs::read_to_string(&output).unwrap();
    let subset: toml::Value = toml::from_str(&original).unwrap();
    let base: toml::Value = toml::from_str(apkg_build::stages::BASE).unwrap();
    assert_eq!(subset["epoch"], base["epoch"]);
    assert_eq!(subset["verify"].as_str(), Some(""));
    let wanted: Vec<_> = base["package"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| {
            matches!(
                p["name"].as_str(),
                Some("sys-libs/zlib" | "app-shells/bash")
            )
        })
        .collect();
    assert_eq!(
        subset["package"]
            .as_array()
            .unwrap()
            .iter()
            .collect::<Vec<_>>(),
        wanted
    );
    let plan = f
        .run(&["bootstrap", "--manifest", file, "--dry-run", "--json"], 0)
        .0;
    let plan: serde_json::Value = serde_json::from_str(&plan).unwrap();
    assert_eq!(plan["total_jobs"], 6);
    assert_eq!(plan["has_guest_verification"], false);
    assert_eq!(plan["packages"][1]["sources"].as_array().unwrap().len(), 10);
    assert_eq!(
        f.run(&["bootstrap", "export", "--manifest", file], 0).0,
        original
    );
    for name in ["sys-libs/zlib", "unknown/name"] {
        let err = f
            .run(
                &["bootstrap", "export", "sys-libs/zlib", name, "-o", file],
                1,
            )
            .1;
        assert!(err.contains(name), "{err}");
        assert_eq!(fs::read_to_string(&output).unwrap(), original);
    }
    assert!(!f.0.join("recipes").exists());
}

#[test]
fn freeze_replaces_all_pins_and_keeps_the_standalone_script() {
    let f = Fixture::new();
    let path = f.0.join("base.toml");
    let file = path.to_str().unwrap();
    fs::write(
        &path,
        r#"
epoch = 2
[[package]]
name = "demo/pkg"
outputs = ["core"]
script = "build_without_azusa"
"#,
    )
    .unwrap();
    let recipe = r#"
[versions]
list = ["1.3", "1.2"]
stable = "1.2"
[[build]]
version = "1.2"
source = ["https://example.invalid/v${PV%.*}/${P}.tgz -> main.tgz", "https://example.invalid/${PV:0:1}/${#PV}/fix"]
script = "ordinary_build"
[[build]]
version = "*"
source = ["https://example.invalid/$P.tgz -> main.tgz"]
"#;
    f.write("build.toml", recipe);
    let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    f.write(
        "metadata.toml",
        format!(
            r#"
[files."main.tgz"]
size = 3
hashes.sha256 = "{hash}"
[files.fix]
size = 3
hashes.sha256 = "{hash}"
"#
        ),
    );
    let freeze = ["bootstrap", "freeze", "--manifest", file];
    let write = ["bootstrap", "freeze", "--manifest", file, "--output", file];
    let check = ["bootstrap", "freeze", "--manifest", file, "--check"];
    let snapshot = f.run(&freeze, 0).0;
    assert!(snapshot.contains("https://example.invalid/v1/pkg-1.2.tgz -> main.tgz"));
    assert!(snapshot.contains("https://example.invalid/1/3/fix"));
    assert!(snapshot.contains("[[package.extra_sources]]"));
    assert!(snapshot.contains("build_without_azusa"));
    assert!(!snapshot.contains("ordinary_build"));
    assert_eq!(snapshot.matches(hash).count(), 2);
    f.run(&write, 0);
    assert_eq!(fs::read_to_string(&path).unwrap(), snapshot);
    f.run(&check, 0);
    assert_eq!(f.run(&freeze, 0).0, snapshot);

    f.write("build.toml", recipe.replace("stable = \"1.2\"", ""));
    assert!(f.run(&check, 1).1.contains("stale"));
    assert_eq!(fs::read_to_string(&path).unwrap(), snapshot);
    f.run(&write, 0);
    let updated = fs::read_to_string(&path).unwrap();
    assert!(updated.contains("pkg-1.3.tgz"));
    assert!(!updated.contains("extra_sources"));

    // An older snapshot still runs independently, including verification of patches.
    fs::remove_dir_all(f.0.join("recipes")).unwrap();
    fs::write(&path, snapshot).unwrap();
    fs::write(f.0.join("main.tgz"), "abc").unwrap();
    fs::write(f.0.join("fix"), "xyz").unwrap();
    let fetch = [
        "bootstrap",
        "--manifest",
        file,
        "--fetch-only",
        "--offline",
        "--arch",
        "arm",
        "--distfiles",
        f.0.to_str().unwrap(),
    ];
    assert!(f.run(&fetch, 1).1.contains("fix: sha256 mismatch"));
    fs::write(f.0.join("fix"), "abc").unwrap();
    f.run(&fetch, 0);
    let mut parallel = fetch.to_vec();
    parallel.extend(["--jobs", "4", "--json"]);
    let result: serde_json::Value = serde_json::from_str(&f.run(&parallel, 0).0).unwrap();
    assert_eq!(result[0]["name"], "main.tgz");
    assert_eq!(result[1]["name"], "fix");
    fs::remove_file(f.0.join("main.tgz")).unwrap();
    fs::remove_file(f.0.join("fix")).unwrap();
    for args in [&fetch[..], &parallel[..]] {
        let (_, err) = f.run(args, 1);
        let errors: Vec<_> = err
            .lines()
            .filter(|s| s.contains("no verified cached source"))
            .collect();
        assert_eq!(errors.len(), 2, "{err}");
        assert!(errors[0].contains("main.tgz"));
        assert!(errors[1].contains("fix"));
    }
    assert!(!f.0.join("recipes").exists());
    assert!(f.run(&check, 1).1.contains("no local recipes checkout"));
}

#[test]
fn freeze_rejects_incomplete_or_dynamic_sources_before_replacing_the_file() {
    let f = Fixture::new();
    let path = f.0.join("base.toml");
    let file = path.to_str().unwrap();
    let input = "epoch=1\n[[package]]\nname='demo/pkg'\noutputs=['core']\nscript='true'\n";
    fs::write(&path, input).unwrap();
    let args = ["bootstrap", "freeze", "--manifest", file, "-o", file];
    let recipe =
        "[versions]\nlist=['2']\n[[build]]\nversion='*'\nsource=['https://example.invalid/src']\n";
    f.write("build.toml", recipe);
    assert!(
        f.run(&args, 1)
            .1
            .contains("missing recipe metadata for src")
    );
    f.write("metadata.toml", "[files.src]\nsize=3\n");
    assert!(f.run(&args, 1).1.contains("missing SHA-256"));
    f.write(
        "metadata.toml",
        "[files.src]\nsize=3\nhashes.sha256='bad'\n",
    );
    assert!(f.run(&args, 1).1.contains("recorded SHA-256"));
    f.write(
        "metadata.toml",
        format!("[files.src]\nsize=3\nhashes.sha256='{}'\n", "f".repeat(64)),
    );
    for (invalid, expected) in [
        (format!("{recipe}source_script=['false']"), "source_script"),
        (recipe.replace("/src", "/$ARCH/src"), "unresolved variable"),
        (
            recipe.replace("/src", "/${PV:0:limit}/src"),
            "unsupported parameter",
        ),
        (
            recipe.replace("/src", "/${#ARCH}/src"),
            "unresolved variable",
        ),
        (recipe.replace("https:", "http:"), "HTTPS"),
        (
            recipe.replace("/src']", "/src','https://example.invalid/another -> src']"),
            "duplicate source",
        ),
    ] {
        f.write("build.toml", invalid);
        let err = f.run(&args, 1).1;
        assert!(err.contains(expected), "{err}");
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), input);
}

#[test]
fn inspect_unsigned_and_explicit_shell_checkout() {
    let f = Fixture::new();
    let root = ["--unsigned-root", "--unsigned", "./seed"];
    let mut shell = vec!["shell"];
    shell.extend(root);
    assert!(f.run(&shell, 1).1.contains("no local recipes directory"));
    f.write(
        "build.toml",
        "[versions]\nlist=['1']\n[[build]]\nversion='*'\nscript=':'\n",
    );
    let mut args = vec!["plan", "pkg"];
    args.extend(root);
    let plan = f.run(&args, 0).0;
    assert!(plan.contains("Root     unsigned packages only"));
    assert!(plan.contains("Unsigned ./seed"));
    args[0] = "check";
    f.run(&args, 0);
    args.push("--bootstrap");
    f.run(&args, 2);
}

#[test]
fn outdated_reports_local_errors_and_checks_the_cache_without_network() {
    let f = Fixture::new();
    let args = ["outdated", "--offline", "--json", "pkg"];
    let recipe = f.write("build.toml", "bad syntax");
    f.write("pkg-1-r2.sh", ":");
    let cache = f.0.join("recipes/.repology_cache.json");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let data = serde_json::json!({"entries":{"pkg":{"timestamp":now,"newest":"2"}}});
    fs::write(&cache, data.to_string()).unwrap();
    let (out, err) = f.run(&args, 1);
    assert!(out.is_empty() && err.contains("build.toml"), "{err}");
    f.write("build.toml", "[[build]]\nversion='*'\n");
    assert!(f.run(&args, 1).1.contains("no versions"));
    fs::remove_file(recipe).unwrap();
    let report: serde_json::Value = serde_json::from_str(&f.run(&args, 0).0).unwrap();
    let mut ci = args.to_vec();
    ci.push("--fail-on-outdated");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&f.run(&ci, 3).0).unwrap(),
        report
    );
    let mut opts = apkg_build::repology::Options::default();
    opts.offline = true;
    let rows = apkg_build::repology::compare(&f.0.join("recipes"), &[], &opts).unwrap();
    assert_eq!(rows[0].status, apkg_build::repology::Status::Outdated);
    assert_eq!(rows[0].upstream.as_deref(), Some("2"));
    assert!(rows[0].error.is_none());
    assert_eq!(
        report,
        serde_json::json!([{"package":"demo/pkg","local":"1","upstream":"2","status":"outdated"}])
    );
    assert!(
        f.run(&["outdated", "--offline", "demo/", "missing"], 1)
            .1
            .contains("missing")
    );
    fs::write(
        &cache,
        r#"{"entries":{"pkg":{"timestamp":0,"newest":"2"}}}"#,
    )
    .unwrap();
    let (out, err) = f.run(&ci, 1);
    assert!(err.contains("no fresh cached result"), "{err}");
    let result: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(result[0]["status"], "error");
    assert!(
        result[0]["error"]
            .as_str()
            .unwrap()
            .contains("no fresh cached result")
    );
    assert!(result[0]["upstream"].is_null());
    ci.extend(["--max-age", "4294967295"]);
    f.run(&ci, 3);
    *ci.last_mut().unwrap() = "0";
    assert!(f.run(&ci, 1).1.contains("--offline"));
}

#[test]
fn strict_checks_every_supported_digest_and_explicit_refresh_can_repair_them() {
    use std::io::{BufRead, BufReader, Write};
    let f = Fixture::new();
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    f.write(
        "build.toml",
        format!(
            r#"
[versions]
list = ['1']
[[build]]
version = '*'
outputs = ['core']
source = ['http://{addr}/test']
"#
        ),
    );
    let check = ["check", "pkg", "--strict"];
    for algo in ["sha1", "sha3-256"] {
        f.write(
            "metadata.toml",
            format!(
                "[files.test]\nsize=3\nhashes.sha256='{}'\nhashes.{algo}='bad'\n",
                "f".repeat(64)
            ),
        );
        let (out, err) = f.run(&check, 1);
        assert!(
            out.is_empty() && err.contains(&format!("invalid {algo}")),
            "{err}"
        );
    }
    let task = std::thread::spawn(move || {
        let (mut conn, _) = server.accept().unwrap();
        let mut lines = BufReader::new(&conn).lines();
        assert!(lines.next().unwrap().unwrap().starts_with("GET /test "));
        for line in lines {
            if line.unwrap().is_empty() {
                break;
            }
        }
        conn.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 3\r\n\r\nabc")
            .unwrap();
    });
    f.run(&["refresh-hashes", "pkg"], 0);
    task.join().unwrap();
    f.run(&check, 0);
    f.run(&["fetch", "pkg", "--offline", "--strict"], 0);
    f.run(&["check", "pkg", "--verify-cache"], 0);
}

#[test]
fn plain_check_avoids_git_until_a_rule_uses_the_epoch() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let git = f.0.join("git");
    fs::write(
        &git,
        "#!/bin/sh\necho called >> \"$GIT_LOG\"\necho 123456\n",
    )
    .unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();
    let log = f.0.join("git-calls");
    let check = || {
        f.cli()
            .env("GIT_LOG", &log)
            .env("PATH", &f.0)
            .args(["check", "pkg"])
            .output()
            .unwrap()
    };
    let recipe = "[versions]\nlist=['1']\n[[build]]\nversion='*'\nengine='make'\n";
    f.write("build.toml", recipe);
    assert!(check().status.success());
    assert!(!log.exists());
    f.write(
        "build.toml",
        format!("{recipe}patches=['SOURCE_DATE_EPOCH:123456?missing.patch']"),
    );
    let result = check();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("missing.patch"));
    assert_eq!(fs::read_to_string(log).unwrap(), "called\n");
}

#[test]
fn bulk_check_reports_each_selection_and_continues_after_errors() {
    let f = Fixture::new();
    f.write(
        "build.toml",
        r#"
[versions]
list = ["1.10", "1.9", "1.10"]
stable = "1.8"
[[build]]
version = "*"
engine = "make"
source = ["https://example.invalid/$P.tar.gz"]
patches = ["ARCH:arm?missing.patch"]
import = ["tool:$PV"]
"#,
    );
    f.write("../tool/tool-1-r1.sh", ":");
    f.write("../tool/tool-1-r2.sh", ":");
    f.write("../broken/build.yaml", "bad: [");
    f.write("../notes/azusa.yaml", "metadata");
    f.write("../../azusa/skipped/build.toml", "broken");
    let args = [
        "check",
        "--all",
        "--all-versions",
        "--bootstrap",
        "--targets",
        "x86_64,arm,amd64",
        "--json",
    ];
    let (out, err) = f.run(&args, 1);
    assert!(err.contains("5 of 12"), "{err}");
    let mut parallel = args.to_vec();
    parallel.push("-j4");
    assert_eq!(f.run(&parallel, 1).0, out);
    let mut cache = args.to_vec();
    cache.push("--verify-cache");
    parallel.push("--verify-cache");
    assert_eq!(f.run(&parallel, 1).0, f.run(&cache, 1).0);
    let rows: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    assert_eq!(rows.len(), 12);
    assert_eq!(rows[0]["package"], "demo/broken");
    assert!(rows[0]["error"].as_str().unwrap().contains("build.yaml"));
    assert_eq!(rows[2]["version"], "1.8");
    assert_eq!(rows[4]["imports"][0], "tool:1.9");
    assert_eq!(rows[6]["sources"][0]["file"], "pkg-1.10.tar.gz");
    assert_eq!(rows[6]["target"], "linux.amd64");
    assert!(rows[7]["error"].as_str().unwrap().contains("missing.patch"));
    assert_eq!(rows[8]["engine"], "script");
    assert_eq!(rows[10]["version"], "1-r2");
    let (text, err) = f.run(&["check", "demo/pkg", "--bootstrap", "--all-targets"], 1);
    assert!(text.is_empty());
    assert!(
        err.contains("1 of 5") && err.contains("linux.arm") && err.contains("missing.patch"),
        "{err}"
    );
    let single: serde_json::Value =
        serde_json::from_str(&f.run(&["check", "pkg", "--arch", "amd64", "--json"], 0).0).unwrap();
    assert_eq!(single[0]["version"], "1.10");
    f.run(&["check", "pkg", "--all"], 2);
    f.run(&["check", "pkg", "--all-versions", "-V", "1"], 2);
    f.run(&["check", "pkg", "--targets", "arm", "--arch", "arm64"], 2);
}

#[test]
fn explicit_epoch_works_in_toml_and_script_plans() {
    let f = Fixture::new();
    f.write("pkg-1.sh", "exit 1");
    f.write(
        "build.toml",
        r#"
[versions]
list = ["1"]
[[build]]
version = "*"
engine = "make"
source = ["https://example.invalid/test-$SOURCE_DATE_EPOCH"]
"#,
    );
    for val in ["0", "1000000000", "4294967295"] {
        let mut args = vec![
            "plan",
            "pkg",
            "--arch",
            "amd64",
            "--json",
            "--source-date-epoch",
            val,
        ];
        for script in [false, true] {
            if script {
                args.push("--script");
            }
            let text = f.run(&args, 0).0;
            let preview: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(preview["variables"]["SOURCE_DATE_EPOCH"], val);
            if !script {
                assert!(
                    text.contains(&format!("https://example.invalid/test-{val}")),
                    "{text}"
                );
            }
        }
    }
    for val in ["-1", "4294967296", "invalid"] {
        f.run(&["build", "pkg", "--source-date-epoch", val], 2);
    }
}

#[test]
fn structured_plan_retains_arguments_paths_hooks_and_deferred_steps() {
    let f = Fixture::new();
    f.write(
        "build.toml",
        r#"
[versions]
list = ["1.10"]
[[build]]
version = "*"
engine = "make"
env = ["DEP=16"]
import = ["sys-devel/lld:$DEP"]
arguments = ["NAME=two words", "VERSION=$PV"]
compile_pre = "echo compiling"
archive_load = true
post_load = "echo inspecting"
"#,
    );
    let plan =
        |args: &[&str]| serde_json::from_str::<serde_json::Value>(&f.run(args, 0).0).unwrap();
    for jobs in [0usize, 3, 65535] {
        let n = jobs.clamp(1, nixvm::resources::MAX_CPUS);
        let preview = plan(&[
            "plan",
            "--json",
            "pkg",
            "--arch",
            "amd64",
            "-j",
            &jobs.to_string(),
        ]);
        assert_eq!(preview["variables"]["NPROC"], n.to_string());
        assert_eq!(preview["steps"][1]["argv"][1], format!("-j{n}"));
    }
    let row = plan(&["plan", "--json", "pkg", "--arch", "amd64", "-j3"]);
    assert_eq!(row["target"], "linux.amd64");
    assert_eq!(row["variables"]["DEP"], "16");
    assert_eq!(row["imports"][0], "sys-devel/lld:16");
    assert_eq!(row["steps"][0]["kind"], "hooks");
    assert_eq!(row["steps"][0]["scripts"][0], "echo compiling");
    assert_eq!(row["steps"][1]["dir"], row["variables"]["WORKDIR"]);
    assert_eq!(
        row["steps"][1]["argv"],
        serde_json::json!(["make", "-j3", "NAME=two words", "VERSION=1.10"])
    );
    assert_eq!(
        row["finalization"],
        serde_json::json!([
            "fixelf",
            "organize",
            "archive",
            "load_archive",
            "post_load",
            "archive"
        ])
    );
    f.write("pkg-2.sh", "exit 1");
    let script = plan(&["plan", "--script", "--json", "pkg"]);
    assert_eq!(script["engine"], "script");
    assert!(script["instructions"].is_null());
    assert_eq!(script["steps"], serde_json::json!([]));
    assert!(!f.0.join("cache").exists());
}

#[test]
fn verified_distfiles_need_no_vm_and_report_all_offline_misses() {
    let f = Fixture::new();
    let data = f.0.join("distfiles");
    fs::create_dir(&data).unwrap();
    let dir = data.to_str().unwrap();
    let recipe = r#"
[versions]
list=["1"]
[[build]]
version="*"
engine="make"
outputs=["core"]
source=["https://example.invalid/a -> demo-$PV", "pypi:test"]
"#;
    f.write("build.toml", recipe);
    let sha = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let metadata = format!(
        "[files.demo-1]\nsize=3\nhashes.sha256='{sha}'\n[files.'test-1.tar.gz']\nsize=3\nhashes.sha256='{sha}'\n"
    );
    let path = f.write("metadata.toml", &metadata);
    let fetch = [
        "fetch",
        "pkg",
        "--offline",
        "--distfiles",
        dir,
        "--json",
        "--strict",
    ];
    let check = [
        "check",
        "pkg",
        "--verify-cache",
        "--distfiles",
        dir,
        "--targets",
        "amd64,arm64",
    ];
    let err = f.run(&fetch, 1).1;
    assert!(
        err.contains("demo-1") && err.contains("test-1.tar.gz"),
        "{err}"
    );
    let mut parallel = fetch.to_vec();
    parallel.push("-j4");
    let missing = f.run(&parallel, 1).1;
    assert!(missing.find("demo-1").unwrap() < missing.find("test-1.tar.gz").unwrap());
    assert!(f.run(&check, 1).1.contains("2 of 2"));
    fs::write(data.join("demo-1"), b"abc").unwrap();
    fs::write(data.join("test-1.tar.gz"), b"xyz").unwrap();
    assert!(f.run(&fetch, 1).1.contains("sha256 mismatch"));
    fs::write(data.join("test-1.tar.gz"), b"abc").unwrap();
    f.run(&check, 0);
    let serial = f.run(&fetch, 0).0;
    assert_eq!(f.run(&parallel, 0).0, serial);
    let out: serde_json::Value = serde_json::from_str(&serial).unwrap();
    assert_eq!(out[0]["hashes"]["sha256"], sha);
    assert_eq!(out[1]["name"], "test-1.tar.gz");
    let export = f.0.join("export");
    let mut copy = parallel;
    copy.extend(["--export-dir", export.to_str().unwrap()]);
    f.run(&copy, 0);
    let dst = export.join("demo-1");
    assert_eq!(fs::read(&dst).unwrap(), b"abc");
    let mut settings = apkg_build::Settings::new("amd64");
    settings.strict = true;
    settings.offline = true;
    settings.distfiles = Some(data.clone());
    let mut files = apkg_build::fetch_sources(&f.0.join("recipes"), "pkg", &settings).unwrap();
    let second = f.0.join("again");
    let repeated = f.0.join("repeat");
    files[1].name = "demo-1".into();
    let results = apkg_build::export_distfiles_with_jobs(&files, &repeated, 2).unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].path, results[1].path);
    assert_eq!(fs::read_dir(repeated).unwrap().count(), 1);
    files[1].info.hashes.insert("sha256".into(), "0".repeat(64));
    assert!(
        apkg_build::export_distfiles(&files, &second)
            .unwrap_err()
            .contains("share the filename")
    );
    assert!(!second.exists());
    fs::write(data.join("demo-1"), b"xyz").unwrap();
    assert!(
        apkg_build::export_distfiles(&files[..1], &second)
            .unwrap_err()
            .contains("sha256 mismatch")
    );
    assert_eq!(fs::read_dir(second).unwrap().count(), 0);
    fs::write(data.join("demo-1"), b"abc").unwrap();
    fs::write(&dst, "xyz").unwrap();
    assert!(f.run(&copy, 1).1.contains("sha256 mismatch"));
    assert_eq!(fs::read(&dst).unwrap(), b"xyz");
    fs::remove_file(&dst).unwrap();
    std::os::unix::fs::symlink(data.join("demo-1"), &dst).unwrap();
    assert!(f.run(&copy, 1).1.contains("regular file"));
    assert_eq!(fs::read_dir(&export).unwrap().count(), 2);
    assert_eq!(fs::read_to_string(path).unwrap(), metadata);
    f.write("build.toml", format!("{recipe}source_script=['exit 1']"));
    assert!(f.run(&check, 1).1.contains("source_script"));
    assert!(f.run(&fetch, 1).1.contains("source_script"));
    assert!(!f.0.join("cache").exists() && !f.0.join("disks").exists());
}
