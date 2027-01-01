//! Package targets for new ports. The package namespace can be new even
//! when the machine that executes its programs uses an existing Linux ABI.
use serde::Deserialize;

use crate::vm::{Target, arch_of};

/// A package architecture and its compatible nixvm guest. Use
/// [`crate::Settings::for_port`] to select one for an independent build.
#[derive(Clone, Debug)]
pub struct Port {
    pub(crate) name: String,
    pub(crate) platform: String,
    pub(crate) abi: Target,
    pub(crate) chost: String,
    pub(crate) gcc_options: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    name: String,
    abi: String,
    chost: Option<String>,
    gcc_options: Option<Vec<String>>,
}

impl Port {
    pub(crate) fn builtin(arch: &str) -> Result<Self, String> {
        let abi = arch_of(arch)?;
        Ok(Self {
            name: abi.name.into(),
            platform: abi.platform.into(),
            abi,
            chost: abi.chost.into(),
            gcc_options: abi.gcc_options.iter().map(|s| s.to_string()).collect(),
        })
    }

    /// Read an additional target from TOML. `abi` selects a built-in execution
    /// ABI and the default toolchain settings. `name` identifies the outputs.
    /// A port cannot shadow a built-in architecture or an alias.
    pub fn parse(text: &str) -> Result<Self, String> {
        let file: File = toml::from_str(text).map_err(|e| format!("port: {e}"))?;
        let name = &file.name;
        if !name.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c))
            || name == "any"
            || arch_of(name).is_ok()
        {
            return Err(format!("invalid or reserved port name: {name:?}"));
        }
        let mut port = Self::builtin(&file.abi)?;
        port.platform = format!("linux.{name}");
        port.name = file.name;
        if let Some(chost) = file.chost {
            if !chost.starts_with(|c: char| c.is_ascii_alphanumeric())
                || !chost
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c))
            {
                return Err(format!("invalid port chost: {chost:?}"));
            }
            port.chost = chost;
        }
        if let Some(options) = file.gcc_options {
            for option in &options {
                let valid = option.split_once('=').is_some_and(|(flag, value)| {
                    matches!(
                        flag,
                        "--with-arch"
                            | "--with-cpu"
                            | "--with-tune"
                            | "--with-fpu"
                            | "--with-float"
                            | "--with-abi"
                    ) && !value.is_empty()
                        && value
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"-._+".contains(&c))
                });
                if !valid {
                    return Err(format!("invalid port GCC option: {option:?}"));
                }
            }
            port.gcc_options = options;
        }
        Ok(port)
    }
}

/// The resolved package namespace, compiler and compatible execution ABI.
#[derive(Debug, Clone, serde::Serialize)]
#[non_exhaustive]
pub struct TargetInfo {
    pub name: String,
    pub aliases: &'static [&'static str],
    pub platform: String,
    pub abi: &'static str,
    pub bits: u32,
    pub chost: String,
    pub gcc_options: Vec<String>,
    pub kernel_arch: &'static str,
    pub libdir: String,
    pub loader: &'static str,
    /// OCI platform to use when bootstrapping from a distribution.
    pub seed_platform: String,
    /// The target requires a distribution or unsigned root.
    pub bootstrap_only: bool,
}

impl From<Port> for TargetInfo {
    fn from(port: Port) -> Self {
        let abi = port.abi;
        let custom = port.name != abi.name;
        Self {
            name: port.name,
            aliases: if custom { &[] } else { abi.aliases },
            platform: port.platform,
            abi: abi.name,
            bits: abi.bits,
            chost: port.chost,
            gcc_options: port.gcc_options,
            kernel_arch: abi.kernel_arch,
            libdir: format!("lib{}", abi.libsuffix),
            loader: abi.loader,
            seed_platform: abi.distro.to_string(),
            bootstrap_only: custom || abi.bootstrap_only,
        }
    }
}

impl crate::Settings {
    /// Describe the selected architecture or custom port without requiring
    /// an installed distribution or an Azusa package index.
    ///
    /// # Errors
    /// The requested architecture is unknown or disagrees with the port.
    pub fn target_info(&self) -> Result<TargetInfo, String> {
        self.resolve().map(Into::into)
    }
}
