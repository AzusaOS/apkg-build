//! Host-side downloads (source files, Repology) and file hashes.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

use sha1::Digest;

use crate::info;

pub const USER_AGENT: &str = "apkg-build/0.1 (https://github.com/AzusaOS/apkg-build)";

fn request(url: &str) -> Result<rsurl::Request, String> {
    Ok(rsurl::Request::new("GET", url)
        .map_err(|e| format!("{url}: {e}"))?
        .follow_redirects(true)
        .header("User-Agent", USER_AGENT)
        // raw bytes: the streaming reader doesn't undo a Content-Encoding
        .header("Accept-Encoding", "identity")
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Some(Duration::from_secs(120))))
}

/// GET `url` into memory. `Ok(None)` on a 404.
pub fn get(url: &str) -> Result<Option<Vec<u8>>, String> {
    let mut r = request(url)?
        .send_reader()
        .map_err(|e| format!("{url}: {e}"))?;
    match r.status() {
        200 => {}
        404 => return Ok(None),
        s => return Err(format!("{url}: HTTP {s}")),
    }
    let mut body = Vec::new();
    r.read_to_end(&mut body)
        .map_err(|e| format!("{url}: {e}"))?;
    Ok(Some(body))
}

/// Download `url` to `tgt`, through `tgt~` so a partial file is never left
/// under the final name.
pub fn download(url: &str, tgt: &Path) -> Result<(), String> {
    info!("Attempting to download: {url}");
    let mut r = request(url)?
        .send_reader()
        .map_err(|e| format!("{url}: {e}"))?;
    if r.status() != 200 {
        return Err(format!("{url}: HTTP error {}", r.status()));
    }
    let tmp = tgt.with_file_name(format!(
        "{}~",
        tgt.file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default()
    ));
    let res = (|| -> io::Result<()> {
        let mut out = File::create(&tmp)?;
        io::copy(&mut r, &mut out)?;
        out.flush()?;
        out.sync_all()
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{url}: {e}"));
    }
    std::fs::rename(&tmp, tgt).map_err(|e| format!("{}: {e}", tgt.display()))
}

/// Where Gentoo's distfiles mirrors keep `fname` (in a directory named by
/// the first byte of its name's BLAKE2b), as the scripts' `download` falls
/// back to.
pub fn gentoo_mirrors(fname: &str) -> Vec<String> {
    let h = hex::encode(blake2::Blake2b512::digest(fname.as_bytes()));
    let dir = &h[..2];
    vec![
        format!("https://ftp.iij.ad.jp/pub/linux/gentoo/distfiles/{dir}/{fname}"),
        format!("https://distfiles.gentoo.org/distfiles/{dir}/{fname}"),
    ]
}

/// The `sha1`, `sha256` and `sha3-256` of a file, hex.
pub fn hash_file(path: &Path) -> io::Result<Vec<(&'static str, String)>> {
    let mut f = File::open(path)?;
    let mut s1 = sha1::Sha1::new();
    let mut s2 = sha2::Sha256::new();
    let mut s3 = sha3::Sha3_256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        s1.update(&buf[..n]);
        s2.update(&buf[..n]);
        s3.update(&buf[..n]);
    }
    Ok(vec![
        ("sha1", hex::encode(s1.finalize())),
        ("sha256", hex::encode(s2.finalize())),
        ("sha3-256", hex::encode(s3.finalize())),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gentoo_layout() {
        assert_eq!(
            gentoo_mirrors("libsepol-3.12.tar.gz")[0],
            "https://ftp.iij.ad.jp/pub/linux/gentoo/distfiles/5c/libsepol-3.12.tar.gz"
        );
    }

    #[test]
    fn hashes_a_file() {
        let dir = std::env::temp_dir().join(format!("apkg-build-hash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x");
        std::fs::write(&f, b"abc").unwrap();
        let h = hash_file(&f).unwrap();
        assert_eq!(
            h[0],
            (
                "sha1",
                "a9993e364706816aba3e25717850c26c9cd0d89d".to_string()
            )
        );
        assert_eq!(
            h[1].1,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            h[2].1,
            "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
