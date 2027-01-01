//! Assemble the small writable root for a self-hosted build. Package files
//! stay on their read-only SquashFS mounts. No distribution layer is mounted.
use std::collections::BTreeMap;
use std::path::PathBuf;

use nixvm::fs::{FsToolMount, MountFs, NodeKind};

use crate::image::Image;
use crate::vm::IMAGE_ROOT;

enum Provider {
    Leaf(usize, NodeKind),
    Shared(Vec<usize>),
}

fn add_children(
    pending: &mut BTreeMap<String, Provider>,
    dir: &str,
    id: usize,
    (name, fs): &mut (&str, FsToolMount),
) -> Result<(), String> {
    let entries = fs.readdir(dir).map_err(|e| format!("{name}/{dir}: {e}"))?;
    for e in entries {
        if e.name == "."
            || e.name == ".."
            || e.name.contains('/')
            || (!dir.contains('/') && e.name.starts_with('.'))
        {
            continue;
        }
        let slot = pending.entry(format!("{dir}/{}", e.name));
        slot.and_modify(|prev| match prev {
            Provider::Shared(ids) if e.kind == NodeKind::Dir => ids.push(id),
            Provider::Leaf(first, NodeKind::Dir) if e.kind == NodeKind::Dir => {
                *prev = Provider::Shared(vec![*first, id]);
            }
            Provider::Leaf(_, kind)
                if e.kind == NodeKind::Dir
                    || (*kind == NodeKind::Symlink && e.kind != NodeKind::Symlink) =>
            {
                *prev = Provider::Leaf(id, e.kind);
            }
            _ => {}
        })
        .or_insert(Provider::Leaf(id, e.kind));
    }
    Ok(())
}

pub(crate) fn assemble(
    image: &Image,
    packages: &[(String, PathBuf)],
    target: Option<&crate::vm::Target>,
) -> Result<(), String> {
    let mut links = BTreeMap::new();
    let mut pending = BTreeMap::new();
    let mut mounts = Vec::new();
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
    let current = crate::bootstrap::alias_targets(packages.iter().map(|(n, _)| n.as_str()));
    for (name, path) in packages {
        if let Some([base, _]) = crate::bootstrap::aliases(name)
            && current.get(&base).is_some_and(|winner| *winner != name)
        {
            continue;
        }
        let mut fs = FsToolMount::open_squashfs(path)
            .map_err(|e| format!("opening {}: {e}", path.display()))?;
        if fs.stat(".skipsymlinks").is_some() {
            continue;
        }
        let mut mount = (name.as_str(), fs);
        for dir in dirs {
            if mount.1.stat(dir).is_some_and(|s| s.kind == NodeKind::Dir) {
                add_children(&mut pending, dir, mounts.len(), &mut mount)?;
            }
        }
        mounts.push(mount);
    }
    // Descend only into directories contributed by multiple packages. A
    // large private subtree (e.g. GCC's headers) still costs one symlink.
    let mut shared = Vec::new();
    while let Some((path, provider)) = pending.pop_first() {
        match provider {
            Provider::Leaf(id, _) => {
                let name = mounts[id].0;
                links.insert(path.clone(), format!("/pkg/main/{name}/{path}"));
            }
            Provider::Shared(ids) => {
                for id in ids {
                    add_children(&mut pending, &path, id, &mut mounts[id])?;
                }
                shared.push(path);
            }
        }
    }
    drop(mounts);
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
        for dir in shared {
            image.mkdir_all(&format!("{IMAGE_ROOT}/{dir}"), 0o755)?;
        }
        for (path, link) in &links {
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
