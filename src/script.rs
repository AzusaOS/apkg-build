//! Building from a `{name}-{version}.sh` script: the script runs as it is,
//! in the sandbox, the way the recipes' own `build.sh` runs it under
//! bubblewrap — from its directory in a copy of the recipes repository,
//! with `common/init.sh` doing the work and writing packages to `/tmp/apkg`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use crate::build::{GUEST_BUILD, GUEST_OUT, GUEST_RECIPES, IMAGE_OUT, Settings};
use crate::recipe::{Package, Script};
use crate::{info, util};

/// The environment a script starts with (`common/env.sh`'s, plus
/// `SOURCE_DATE_EPOCH`).
fn script_env(pkg: &Package, script: &Script, settings: &Settings, ncpus: usize) -> Vec<String> {
    let mut env = vec![
        "HOME=/root".to_string(),
        "HOSTNAME=localhost".into(),
        "LC_ALL=C.utf8".into(),
        format!("PATH={GUEST_BUILD}/bin:/usr/sbin:/usr/bin:/sbin:/bin"),
        format!("NPROC={ncpus}"),
        format!("SOURCE_DATE_EPOCH={}", pkg.epoch_of(&script.path)),
    ];
    if let Ok(t) = std::env::var("TERM") {
        env.push(format!("TERM={t}"));
    }
    if settings.debug {
        env.push("DEBUG=1".into());
    }
    env
}

/// Build `pkg` with `script`; returns the packages it wrote.
pub fn build(
    pkg: &Package,
    script: &Script,
    settings: &Settings,
    repo: &std::path::Path,
) -> Result<Vec<PathBuf>, String> {
    let file = script
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    info!("Building {} {} from {file}", pkg.full_name, script.version);
    let vm = settings.vm(
        repo,
        &format!("{}.{}-{}", pkg.category(), pkg.name(), script.version),
    )?;

    let exec = if fs::metadata(&script.path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0) {
        format!("./{}", util::shell_quote(&file))
    } else {
        format!("/bin/bash ./{}", util::shell_quote(&file))
    };
    let cwd = format!("{GUEST_RECIPES}/{}", pkg.full_name);
    let mut argv = vec!["/usr/bin/env".to_string(), "-i".into()];
    argv.extend(script_env(pkg, script, settings, vm.ncpus()));
    argv.extend([
        "/bin/bash".into(),
        "-c".into(),
        format!("dbus-uuidgen --ensure=/etc/machine-id 2>/dev/null || true; exec {exec}"),
    ]);
    // the host's terminal: DEBUG=1 drops into an interactive shell on error
    let res = vm.interactive(&cwd, argv, &[]).and_then(|code| {
        if code != 0 {
            return Err(format!("{file} failed with exit code {code}"));
        }
        // what the script wrote: the packages of this name
        let prefix = format!("{}.{}.", pkg.category(), pkg.name());
        let img = vm.image();
        let made: Vec<String> = img
            .read_dir(IMAGE_OUT)
            .map_err(|e| format!("{GUEST_OUT}: {e}"))?
            .into_iter()
            .map(|(n, _)| n)
            .filter(|n| n.starts_with(&prefix) && n.ends_with(".squashfs"))
            .map(|n| format!("{IMAGE_OUT}/{n}"))
            .collect();
        crate::build::export(img, &made, &settings.out_dir)
    });
    vm.cleanup(settings.keep);
    res
}
