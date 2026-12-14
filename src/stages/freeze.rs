//! Refresh source pins from declarative recipes. The bootstrap owns the
//! package order, outputs and scripts. No checkout code runs during a freeze.
use std::path::Path;

use super::{Entry, Manifest, Pin, component, split_source, valid_name};
use crate::recipe::Package;
use crate::util::expand;

impl Manifest {
    /// Resolve a bootstrap template against a local recipes checkout, without
    /// downloading anything. Each package's previous pins are replaced in full.
    /// The result is a standalone manifest suitable for embedding or --manifest.
    pub fn freeze(repo: &Path, template: &str) -> Result<String, String> {
        let mut manifest: Self =
            toml::from_str(template).map_err(|e| format!("bootstrap template: {e}"))?;
        for entry in &mut manifest.package {
            if !valid_name(&entry.name) {
                return Err(format!("invalid bootstrap package: {}", entry.name));
            }
            let pkg = Package::find(repo, &entry.name)?;
            entry
                .freeze(&pkg)
                .map_err(|e| format!("{}: {e}", pkg.full_name))?;
        }
        let text = toml::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
        // Use the same validation as an actual build before replacing an existing file.
        Self::parse(&text)?;
        Ok(format!(
            "# Edit package order, outputs and scripts here. Refresh pins with apkg-build bootstrap freeze.\n{text}"
        ))
    }
}

impl Entry {
    fn freeze(&mut self, pkg: &Package) -> Result<(), String> {
        let config = pkg.read_config()?;
        let versions = config.versions.as_ref().ok_or("missing versions")?;
        let version = versions.preferred().ok_or("no recipe versions")?;
        if !component(version) {
            return Err(format!("invalid recipe version {version:?}"));
        }
        let rule = config
            .instructions_for(version)
            .ok_or_else(|| format!("no matching build rule for {version}"))?;
        if !rule.source_script.is_empty() {
            return Err("source_script cannot be frozen, list the sources explicitly".into());
        }
        let meta = pkg.read_metadata()?;
        let vars = crate::build::version_vars(pkg, version);
        let mut pins = rule.source.iter().map(|raw| {
            // Ordinary recipe expansion maps unknown variables to an empty
            // string. A frozen URL must be independent of the build environment.
            for reference in raw.split('$').skip(1) {
                let word = reference.strip_prefix('{').unwrap_or(reference);
                let name = word
                    .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .next()
                    .unwrap();
                let op = &word[name.len()..];
                if reference.starts_with('{')
                    && !op.starts_with(['}', '-', '+', '%', '#', '/'])
                    && !op.starts_with(":-")
                    && !op.starts_with(":+")
                {
                    return Err(format!("unsupported variable expansion in source {raw:?}"));
                }
                if !vars.contains_key(name) {
                    return Err(format!("unresolved variable in source {raw:?}"));
                }
            }
            let source = expand(raw, &vars);
            let (url, file) = split_source(&source);
            if !url.starts_with("https://") {
                return Err(format!("expected a static HTTPS source, got {raw:?}"));
            }
            let info = meta
                .files
                .get(&file)
                .ok_or_else(|| format!("missing recipe metadata for {file}"))?;
            let sha256 = info
                .hashes
                .get("sha256")
                .ok_or_else(|| format!("missing SHA-256 for {file}"))?
                .to_ascii_lowercase();
            Ok(Pin {
                source,
                size: info.size,
                sha256,
            })
        });
        let first = pins.next().ok_or("no static recipe sources")??;
        self.version = version.into();
        self.source = Some(first.source);
        self.size = Some(first.size);
        self.sha256 = Some(first.sha256);
        self.extra_sources = pins.collect::<Result<_, _>>()?;
        Ok(())
    }
}
