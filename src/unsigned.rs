//! Assemble the small writable root for a self-hosted build. Package files
//! stay on their read-only SquashFS mounts. No distribution layer is mounted.
use std::collections::BTreeMap;
use std::path::PathBuf;

use nixvm::fs::{FsToolMount, MountFs, NodeKind};

use crate::image::Image;
use crate::vm::IMAGE_ROOT;

pub(crate) fn assemble(
    image: &Image,
    packages: &[(String, PathBuf)],
    target: Option<&crate::vm::Target>,
) -> Result<(), String> {
    let mut links = BTreeMap::new();
    let dirs = [
        "bin",
        "sbin",
        "lib",
        "lib64",
        "libexec",
        "include",
        "share",
        "pkgconfig",
    ];
    for (name, path) in packages {
        let mut fs = FsToolMount::open_squashfs(path)
            .map_err(|e| format!("opening {}: {e}", path.display()))?;
        if fs.stat(".skipsymlinks").is_some() {
            continue;
        }
        for dir in dirs {
            if !fs.stat(dir).is_some_and(|s| s.kind == NodeKind::Dir) {
                continue;
            }
            let entries = fs.readdir(dir).map_err(|e| format!("{name}/{dir}: {e}"))?;
            for e in entries {
                if e.name.starts_with('.') || e.name.contains('/') {
                    continue;
                }
                let key = format!("{dir}/{}", e.name);
                // Prefer a real file over a development symlink to the same library.
                let link = format!("/pkg/main/{name}/{key}");
                let is_alias = e.kind == NodeKind::Symlink;
                let entry = links.entry(key).or_insert_with(|| (is_alias, link.clone()));
                if entry.0 && !is_alias {
                    *entry = (false, link);
                }
            }
        }
    }
    let needs_setarch = target.is_some_and(|t| t.personality.is_some());
    let guest_compressor = target.is_none_or(|t| !t.cross_cpu());
    for tool in ["bin/env", "bin/bash"]
        .into_iter()
        .chain(needs_setarch.then_some("bin/setarch"))
        .chain(guest_compressor.then_some("bin/mksquashfs"))
    {
        if !links.contains_key(tool) {
            return Err(format!(
                "unsigned root is missing /{tool} in its package set"
            ));
        }
    }
    let setup = || -> std::io::Result<()> {
        for d in dirs.into_iter().chain([
            "root", "usr", "etc", "var/tmp", "run", "home", "tmp", "pkg/main",
        ]) {
            image.mkdir_all(&format!("{IMAGE_ROOT}/{d}"), 0o755)?;
        }
        for dir in dirs {
            image.symlink(&format!("/{dir}"), &format!("{IMAGE_ROOT}/usr/{dir}"))?;
        }
        for (path, (_, link)) in &links {
            image.symlink(link, &format!("{IMAGE_ROOT}/{path}"))?;
        }
        if !links.contains_key("bin/sh") {
            image.symlink("bash", &format!("{IMAGE_ROOT}/bin/sh"))?;
        }
        for (name, text) in [
            ("passwd", "root:x:0:0:root:/root:/bin/bash\n"),
            ("group", "root:x:0:\n"),
            ("hosts", "127.0.0.1 localhost\n"),
            ("ld.so.conf", "/lib64\n/lib\n"),
        ] {
            image.write(&format!("{IMAGE_ROOT}/etc/{name}"), text.as_bytes(), 0o644)?;
        }
        Ok(())
    };
    setup().map_err(|e| format!("assembling unsigned root: {e}"))
}
