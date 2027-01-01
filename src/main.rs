//! Command line for building and maintaining AzusaOS recipes.

mod watch;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use apkg_build::__private::{json_stdout, stdout};
use apkg_build::recipe::Package;
use apkg_build::{Port, Settings, convert, info, inspect, repo, repology};
use clap::{Args, Parser, Subcommand};

#[derive(Parser)]
#[command(version, about = "Build AzusaOS packages in a nixvm sandbox")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Update (git pull) the recipes repository.
    Update,
    /// Build an independent base system from source in three stages.
    Bootstrap(BootstrapOpts),
    /// Inspect SquashFS files or a package directory without a VM or checkout.
    Archive(ArchiveOpts),
    /// Compare two SquashFS files or package directories. Exit 3 for tree differences.
    Compare(CompareOpts),
    /// Describe supported package targets without a checkout or guest.
    Targets {
        /// Show a single architecture or alias.
        #[arg(long)]
        arch: Option<String>,
        /// Describe a custom port instead of the built-in targets.
        #[arg(long, value_name = "FILE", conflicts_with = "arch", value_parser = read_port)]
        port: Option<Port>,
        /// Print the resolved ABI and toolchain details as a JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Build a package by category/name or unambiguous name.
    Build {
        package: String,
        #[command(flatten)]
        opts: BuildOpts,
        /// Require recorded SHA-256 or SHA3-256 digests and declared outputs.
        #[arg(long, conflicts_with = "script")]
        strict: bool,
        /// Permit intentional jobs that produce no packages. Declared outputs are still required.
        #[arg(long, conflicts_with = "strict")]
        allow_empty: bool,
        /// Look here before the source cache. Requires recorded strong hashes.
        #[arg(long, value_name = "DIR", conflicts_with = "script")]
        distfiles: Option<PathBuf>,
        /// Mirror verified fallback downloads to Azusa S3 using the host aws CLI.
        #[arg(long, conflicts_with_all = ["offline", "script"])]
        upload_sources: bool,
    },
    /// Validate local recipes without running a VM or fetching sources.
    Check(CheckOpts),
    /// Prefetch or verify a declarative recipe's static downloads without running a VM.
    Fetch {
        package: String,
        #[command(flatten)]
        target: TargetOpts,
        /// Verify cached files without a network or metadata changes.
        #[arg(long)]
        offline: bool,
        /// Apply the same digest and output requirements as a strict build.
        #[arg(long)]
        strict: bool,
        /// Check files here before the cache. Requires recorded strong hashes.
        #[arg(long, value_name = "DIR")]
        distfiles: Option<PathBuf>,
        /// Copy the verified downloads to DIR, preserving existing files.
        #[arg(long, value_name = "DIR")]
        export_dir: Option<PathBuf>,
        /// Print the verified names, local paths, sizes and digests as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show selected rules, variables, sources and commands without running them.
    Plan {
        package: String,
        /// Print a structured plan with argument arrays and initial variables.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        opts: InspectOpts,
    },
    /// Re-download upstream sources and replace their recorded hashes without building.
    RefreshHashes {
        package: String,
        #[command(flatten)]
        target: TargetOpts,
    },
    /// Open a shell in the build sandbox, optionally in a recipe directory.
    Shell {
        package: Option<String>,
        #[command(flatten)]
        opts: BuildOpts,
    },
    /// Generate build.toml from scripts. By default select all script-only packages.
    Convert(ConvertOpts),
    /// Migrate build.yaml and metadata.yaml to TOML for one or all packages.
    Migrate(ConvertOpts),
    /// List newer upstream versions via Repology. Filter by category/, category/name or name.
    Outdated {
        filters: Vec<String>,
        /// Use the local Repology cache only.
        #[arg(long)]
        offline: bool,
        /// Accept entries younger than this age (default 86400). Zero forces refresh.
        #[arg(long, value_name = "SECONDS")]
        max_age: Option<u64>,
        /// Exit 3 if newer versions were found. Errors take precedence.
        #[arg(long)]
        fail_on_outdated: bool,
        /// Print a JSON array of package version comparisons.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
struct Architecture {
    /// Built-in target (amd64, arm64, 386, arm or armv6).
    #[arg(long, default_value_t = apkg_build::host_arch().to_string())]
    arch: String,
    /// TOML definition of a new port using a compatible guest ABI.
    #[arg(long, value_name = "FILE", conflicts_with = "arch", value_parser = read_port)]
    port: Option<Port>,
}

fn read_port(file: &str) -> Result<Port, String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    Port::parse(&text)
}

impl Architecture {
    fn settings(&self) -> Settings {
        match &self.port {
            Some(port) => Settings::for_port(port.clone()),
            None => Settings::new(&self.arch),
        }
    }
}

#[derive(Subcommand)]
enum BootstrapAction {
    /// Copy the pinned manifest without a checkout. Subsets omit the full guest check.
    Export {
        /// Include libxcrypt, Texinfo and gettext in the embedded toolchain.
        #[arg(long)]
        extended: bool,
        /// Exact category/name entries in the manifest. Default to the entire manifest.
        #[arg(value_name = "PACKAGE")]
        packages: Vec<String>,
        /// Write atomically to a file instead of stdout.
        #[arg(long, short, value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// Refresh the manifest's source pins from a local recipes checkout.
    Freeze {
        /// Local recipes checkout (defaults to APKG_RECIPES or normal discovery).
        #[arg(long, value_name = "DIR")]
        recipes: Option<PathBuf>,
        /// Write atomically to a file instead of stdout.
        #[arg(long, short, value_name = "FILE")]
        output: Option<PathBuf>,
        /// Fail if the input manifest differs from the regenerated snapshot.
        #[arg(long, conflicts_with = "output")]
        check: bool,
    },
}

#[derive(Args)]
struct BootstrapOpts {
    #[command(subcommand)]
    action: Option<BootstrapAction>,
    /// Use an alternative self-contained stage manifest.
    #[arg(long, global = true, value_name = "FILE")]
    manifest: Option<PathBuf>,
    #[command(flatten)]
    architecture: Architecture,
    /// Initial distribution image for stage 1 (default Debian).
    #[arg(long)]
    image: Option<String>,
    /// Install an extra distribution package in stage 1. Repeatable.
    #[arg(long, value_name = "NAME", conflicts_with = "unsigned_root")]
    bootstrap_pkg: Vec<String>,
    /// Also start stage 1 from an existing unsigned toolchain, without an image.
    #[arg(long, requires = "unsigned", conflicts_with = "image")]
    unsigned_root: bool,
    /// Give all stage 1 jobs the same complete unsigned seed, allowing concurrent builds.
    #[arg(long, requires = "unsigned_root", conflicts_with_all = ["fetch_only", "test_root", "prepare_only"])]
    fixed_seed: bool,
    /// Seed stage 1 with an unsigned package or directory. Repeatable.
    #[arg(long, value_name = "PATH")]
    unsigned: Vec<PathBuf>,
    /// Directory for stage1, stage2, stage3 and the checkpoint file.
    #[arg(long, default_value = "bootstrap-out")]
    out_dir: PathBuf,
    /// Read pinned source archives directly from this directory.
    #[arg(long)]
    distfiles: Option<PathBuf>,
    /// Verify and continue an existing run.
    #[arg(long, conflicts_with = "fetch_only")]
    resume: bool,
    /// Pause after N new package builds. Continue with --resume.
    #[arg(long, value_name = "N", conflicts_with_all = ["report", "verify_only", "test_root"])]
    max_builds: Option<std::num::NonZeroUsize>,
    /// Stop after stage N.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..=3))]
    through: u8,
    /// Print the build order without starting a VM or fetching anything.
    #[arg(long, group = "report")]
    dry_run: bool,
    /// Fetch or verify all pinned sources without starting a VM.
    #[arg(long, group = "report")]
    fetch_only: bool,
    /// Prepare the distribution and build tools without fetching sources or building packages.
    #[arg(long,group="report",conflicts_with_all=["unsigned","resume","verify_only","through","distfiles"])]
    prepare_only: bool,
    /// Copy the verified downloads to DIR, preserving existing files.
    #[arg(long, requires = "fetch_only", value_name = "DIR")]
    export_dir: Option<PathBuf>,
    /// Show recorded package jobs in a live or stopped workspace.
    #[arg(long, group = "report", conflicts_with_all = ["resume", "verify_only", "through"])]
    status: bool,
    /// Follow checkpoint changes until the writer stops. Poll every 5 seconds by default.
    #[arg(long, requires = "status", num_args = 0..=1, default_missing_value = "5",
        value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..=3600))]
    watch: Option<u64>,
    /// Print the plan, prepared root, status, verification or source list as JSON.
    #[arg(long, requires = "report")]
    json: bool,
    /// Check completed jobs and archive hashes offline, without running guest scripts.
    #[arg(long, group = "report", conflicts_with = "resume")]
    verify_only: bool,
    /// Verify recorded archives even if the selected stages are incomplete.
    #[arg(long, requires = "verify_only")]
    allow_partial: bool,
    /// Run the manifest's guest verification offline on --unsigned inputs, without a checkpoint.
    #[arg(long, value_name = "STAGE", requires = "unsigned",
        value_parser = clap::value_parser!(u8).range(1..=3),
        conflicts_with_all = ["report", "verify_only", "resume", "through", "image", "bootstrap_pkg", "distfiles"])]
    test_root: Option<u8>,
    /// Require cached sources and a cached initial seed.
    #[arg(long)]
    offline: bool,
    /// CPUs per guest. Also controls concurrent transfers and checkpoint hashes (default 1, maximum 16).
    #[arg(short, long)]
    jobs: Option<usize>,
    /// Concurrent packages in stages 2 and 3, also stage 1 with --fixed-seed (1–16, default 1).
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=16),
        conflicts_with_all = ["report", "verify_only", "test_root"])]
    package_jobs: Option<u8>,
    /// Memory ceiling in GiB per guest.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=(u64::MAX >> 30)))]
    mem: Option<u64>,
    /// Directory for sparse build disks.
    #[arg(long)]
    build_dir: Option<PathBuf>,
    /// Maximum sparse build disk in GiB (default 128).
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..16384))]
    disk_size: Option<u64>,
    /// Keep each build's disk after it finishes.
    #[arg(long)]
    keep: bool,
}

#[derive(Args)]
struct ArchiveOpts {
    /// One or more files or directories of .squashfs packages.
    #[arg(required = true, value_name = "PATH")]
    paths: Vec<PathBuf>,
    /// Include the sorted directory tree, permissions, sizes and link targets.
    #[arg(long, short)]
    list: bool,
    /// Read each regular file and check its size. With --list, include file hashes.
    #[arg(long)]
    verify: bool,
    /// Number of concurrent archive readers.
    #[arg(short, long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=16))]
    jobs: u8,
    /// Print a JSON array of archive reports.
    #[arg(long)]
    json: bool,
}

impl ArchiveOpts {
    fn run(self) -> Result<i32, String> {
        let mut paths = Vec::new();
        for path in self.paths {
            if path.is_dir() {
                let files = apkg_build::archive::files(&path)?;
                if files.is_empty() {
                    return Err(format!("{}: no .squashfs files", path.display()));
                }
                paths.extend(files);
            } else {
                paths.push(path);
            }
        }
        let jobs = usize::from(self.jobs);
        // Bound memory for text listings. JSON is only emitted after all
        // archives have been checked, so a failure never leaves partial JSON.
        let batch = if self.json { paths.len().max(1) } else { jobs };
        let mut reports = Vec::new();
        for report in paths.chunks(batch).flat_map(|group| {
            apkg_build::archive::inspect_many(group, self.list, self.verify, jobs)
        }) {
            let report = report?;
            if self.json {
                reports.push(report);
                continue;
            }
            stdout(|out| {
                writeln!(
                    out,
                    "{}  {} bytes  {}  {}",
                    report.sha256,
                    report.size,
                    report.compression,
                    report.path.display()
                )?;
                if let Some(entries) = report.entries {
                    for e in entries {
                        write!(
                            out,
                            "  {:7} {:04o} {}:{} {:>10} ",
                            e.kind, e.mode, e.uid, e.gid, e.size
                        )?;
                        if let Some(hash) = e.sha256 {
                            write!(out, "{hash}  ")?;
                        }
                        write!(out, "{}", e.path)?;
                        if let Some(target) = e.target {
                            write!(out, " -> {target}")?;
                        }
                        writeln!(out)?;
                    }
                }
                Ok(())
            })?;
        }
        if self.json {
            json_stdout(&reports, false)?;
        }
        Ok(0)
    }
}

#[derive(Args)]
struct CompareOpts {
    before: PathBuf,
    after: PathBuf,
    /// Read BEFORE from a saved archive --list --verify --json inventory.
    #[arg(long)]
    before_json: bool,
    /// Read AFTER from a saved archive --list --verify --json inventory.
    #[arg(long)]
    after_json: bool,
    /// Exit 3 for different archive bytes even when the contents are equivalent.
    #[arg(long)]
    require_identical: bool,
    /// Ignore differences in file and directory modification times.
    #[arg(long)]
    ignore_mtime: bool,
    /// Number of archive pairs to compare concurrently.
    #[arg(short, long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=16))]
    jobs: u8,
    /// Print a JSON array of archive summaries and changed paths.
    #[arg(long)]
    json: bool,
}

impl CompareOpts {
    fn inventory(
        &self,
        path: &std::path::Path,
        saved: bool,
    ) -> Result<Vec<apkg_build::archive::Report>, String> {
        if saved {
            let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
            return serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()));
        }
        let paths = if path.is_dir() {
            apkg_build::archive::files(path)?
        } else {
            vec![path.to_owned()]
        };
        apkg_build::archive::inspect_many(&paths, true, true, self.jobs.into())
            .into_iter()
            .collect()
    }

    fn run(self) -> Result<i32, String> {
        let reports = if self.before_json || self.after_json {
            apkg_build::archive::compare_reports(
                self.inventory(&self.before, self.before_json)?,
                self.inventory(&self.after, self.after_json)?,
                self.ignore_mtime,
            )?
        } else {
            apkg_build::archive::compare(
                &self.before,
                &self.after,
                self.ignore_mtime,
                usize::from(self.jobs),
            )?
        };
        if self.json {
            json_stdout(&reports, false)?;
        } else {
            stdout(|out| {
                for r in &reports {
                    match (&r.before, &r.after) {
                        (None, Some(b)) => writeln!(out, "added  {}", b.path.display())?,
                        (Some(a), None) => writeln!(out, "removed  {}", a.path.display())?,
                        (Some(a), Some(b)) => {
                            let result = if r.byte_identical {
                                "identical"
                            } else if r.equivalent {
                                "equivalent"
                            } else {
                                "changed"
                            };
                            writeln!(
                                out,
                                "{result}  {} -> {}",
                                a.path.display(),
                                b.path.display()
                            )?;
                        }
                        _ => unreachable!(),
                    }
                    for change in &r.changes {
                        writeln!(out, "  {}  {}", change.fields.join(", "), change.path)?;
                    }
                }
                Ok(())
            })?;
        }
        let success = reports
            .iter()
            .all(|r| r.equivalent && (!self.require_identical || r.byte_identical));
        Ok(if success { 0 } else { 3 })
    }
}

impl BootstrapOpts {
    fn run(self) -> Result<i32, String> {
        use apkg_build::stages::{BASE, Manifest};
        let extended = matches!(
            self.action,
            Some(BootstrapAction::Export { extended: true, .. })
        );
        let input = match (&self.manifest, extended) {
            // Global --manifest can appear either side of the subcommand.
            (Some(_), true) => return Err("--extended cannot be combined with --manifest".into()),
            (None, true) => Some(Manifest::extended()?),
            (Some(path), false) => Some(
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?,
            ),
            (None, false) => None,
        };
        let text = input.as_deref().unwrap_or(BASE);
        if let Some(BootstrapAction::Export {
            packages, output, ..
        }) = self.action
        {
            let exported = Manifest::export(text, &packages)?;
            return write_manifest(output, &exported);
        }
        if let Some(BootstrapAction::Freeze {
            recipes,
            output,
            check,
        }) = self.action
        {
            let root = recipes.unwrap_or_else(repo::path);
            if !root.is_dir() {
                return Err(format!("no local recipes checkout at {}", root.display()));
            }
            let frozen = Manifest::freeze(&root, text)?;
            if check {
                if frozen != text {
                    return Err(
                        "bootstrap manifest is stale, run bootstrap freeze to refresh it".into(),
                    );
                }
                return Ok(0);
            }
            return write_manifest(output, &frozen);
        }
        let manifest = Manifest::parse(text)?;
        let mut s = self.architecture.settings();
        s.bootstrap = self.image;
        s.bootstrap_packages = self.bootstrap_pkg;
        s.unsigned_root = self.unsigned_root;
        s.fixed_seed = self.fixed_seed;
        s.unsigned = self.unsigned;
        s.distfiles = self.distfiles;
        s.jobs = self.jobs;
        s.mem_gb = self.mem;
        s.out_dir = self.out_dir;
        s.offline = self.offline;
        s.keep = self.keep;
        if let Some(path) = self.build_dir {
            s.build_root = path;
        }
        if let Some(gib) = self.disk_size {
            s.disk_size = gib << 30;
        }
        if let Some(stage) = self.test_root {
            manifest.test_root(&s, stage)?;
            info!("Stage {stage} guest verification passed");
        } else if self.prepare_only {
            let root = s.prepare_bootstrap()?;
            if self.json {
                json_stdout(&root, true)?;
            } else {
                stdout(|out| {
                    writeln!(out, "{}  {}", root.target.platform, root.manifest_digest)?;
                    writeln!(out, "Root   {}", root.root.display())?;
                    writeln!(out, "Tools  {}", root.tools.display())
                })?;
            }
        } else if let Some(interval) = self.watch {
            watch::follow(&manifest, &s.out_dir, interval, self.json)?;
        } else if self.status {
            let status = manifest.status(&s.out_dir)?;
            if self.json {
                json_stdout(&status, true)?;
            } else {
                stdout(|out| {
                    writeln!(
                        out,
                        "{}/{} package jobs recorded, {} archives",
                        status.completed_jobs, status.total_jobs, status.archives
                    )?;
                    if let Some(image) = status.image_digest {
                        writeln!(out, "Stage 1 image: {image}")?;
                    }
                    if let Some(stages) = status.guest_checks_passed {
                        if stages.is_empty() {
                            writeln!(out, "No passing guest checks recorded for this script")?;
                        }
                        for stage in stages {
                            writeln!(out, "Stage {stage} guest verification passed")?;
                        }
                    }
                    if let Some(next) = status.next {
                        writeln!(
                            out,
                            "Next job: stage{} {} {}",
                            next.stage, next.package, next.version
                        )?;
                    }
                    Ok(())
                })?;
            }
        } else if self.verify_only {
            let status = manifest.verify_status(&s, self.through, self.allow_partial)?;
            if self.json {
                json_stdout(&status, true)?;
            }
        } else if self.dry_run && self.json {
            json_stdout(&manifest.preview(&s, self.through)?, true)?;
        } else if self.dry_run {
            let plan = manifest.plan(&s, self.through)?;
            stdout(|out| writeln!(out, "{plan}"))?;
        } else if self.fetch_only {
            let files = manifest.fetch_sources(&s)?;
            report_sources(files, self.export_dir, self.json, s.jobs)?;
        } else {
            let complete = manifest.run_batch(
                &s,
                self.through,
                self.resume,
                self.package_jobs.unwrap_or(1).into(),
                self.max_builds.map(std::num::NonZeroUsize::get),
            )?;
            if !complete {
                info!("Paused at the package build limit. Continue with --resume.");
            }
        }
        Ok(0)
    }
}

fn write_manifest(output: Option<PathBuf>, text: &str) -> Result<i32, String> {
    if let Some(path) = output {
        apkg_build::__private::write_atomic(&path, text.as_bytes())
            .map_err(|e| format!("{}: {e}", path.display()))?;
    } else {
        stdout(|out| write!(out, "{text}"))?;
    }
    Ok(0)
}

fn report_sources(
    files: Vec<apkg_build::Distfile>,
    export: Option<PathBuf>,
    json: bool,
    jobs: Option<usize>,
) -> Result<(), String> {
    let files = if let Some(dir) = export {
        apkg_build::export_distfiles_with_jobs(&files, &dir, jobs.unwrap_or(1))?
    } else {
        files
    };
    if json {
        json_stdout(&files, true)?;
    } else {
        stdout(|out| {
            for file in &files {
                writeln!(
                    out,
                    "{}  {} bytes  {}",
                    file.name,
                    file.info.size,
                    file.path.display()
                )?;
            }
            Ok(())
        })?;
        info!("Verified {} source files", files.len());
    }
    Ok(())
}

#[derive(Args)]
struct ConvertOpts {
    package: Option<String>,
    /// Print proposed TOML and report conflicts without writing files.
    #[arg(long)]
    dry_run: bool,
    /// Replace existing TOML destinations.
    #[arg(long)]
    force: bool,
    /// Write review copies under DIR/category/name, leaving the source package intact.
    #[arg(long, value_name = "DIR")]
    out_dir: Option<PathBuf>,
}

#[derive(Args)]
struct TargetOpts {
    /// Select a package version (default: the latest).
    #[arg(short = 'V', long = "pkg-version", alias = "ver")]
    version: Option<String>,
    #[command(flatten)]
    architecture: Architecture,
    /// Override the initial SOURCE_DATE_EPOCH in Unix seconds (default from the recipe).
    #[arg(long, value_name = "SECONDS")]
    source_date_epoch: Option<u32>,
    /// Guest CPUs (default all). For checks and fetches, workers (default 1, maximum 16).
    #[arg(short, long)]
    jobs: Option<usize>,
    /// Use a distribution root without apkg. Use --bootstrap=IMAGE for alpine
    /// or a registry reference. A bare --bootstrap selects Debian.
    #[arg(long, value_name = "IMAGE", num_args = 0..=1, require_equals = true, default_missing_value = "debian")]
    bootstrap: Option<String>,
    /// Extra distribution package to install with the bootstrap tools. Repeatable.
    #[arg(long, value_name = "NAME", requires = "bootstrap")]
    bootstrap_pkg: Vec<String>,
    /// Use only the supplied unsigned packages as the entire guest root.
    #[arg(long, requires = "unsigned", conflicts_with = "bootstrap")]
    unsigned_root: bool,
    /// Unsigned .squashfs file or directory of packages to overlay in /pkg/main. Repeatable.
    #[arg(long, value_name = "PATH")]
    unsigned: Vec<PathBuf>,
}

impl TargetOpts {
    fn settings(&self) -> Settings {
        let mut s = self.architecture.settings();
        s.version.clone_from(&self.version);
        s.source_date_epoch = self.source_date_epoch;
        s.jobs = self.jobs;
        s.bootstrap.clone_from(&self.bootstrap);
        s.unsigned.clone_from(&self.unsigned);
        s.unsigned_root = self.unsigned_root;
        s.bootstrap_packages.clone_from(&self.bootstrap_pkg);
        s
    }
}

#[derive(Args)]
struct InspectOpts {
    #[command(flatten)]
    target: TargetOpts,
    /// Select the .sh script even if a declarative recipe exists.
    #[arg(long)]
    script: bool,
    /// Check the declared outputs and recorded hashes of static sources.
    #[arg(long, conflicts_with = "script")]
    strict: bool,
}

#[derive(Args)]
struct CheckOpts {
    /// Package name or category/name.
    #[arg(required_unless_present = "all", conflicts_with = "all")]
    package: Option<String>,
    /// Check every package in the standard bulk categories.
    #[arg(long)]
    all: bool,
    /// Check all listed and stable versions or every script revision.
    #[arg(long, conflicts_with = "version")]
    all_versions: bool,
    /// Also require every static download locally and verify the recorded hashes.
    #[arg(long, conflicts_with = "script")]
    verify_cache: bool,
    /// Look here before the cache when checking downloads.
    #[arg(long, requires = "verify_cache", value_name = "DIR")]
    distfiles: Option<PathBuf>,
    /// Check each built-in target (use --bootstrap or --unsigned-root).
    #[arg(long, conflicts_with_all = ["arch", "port", "targets"])]
    all_targets: bool,
    /// Comma-separated architectures, e.g. amd64,arm64.
    #[arg(long, value_delimiter = ',', conflicts_with_all = ["arch", "port"])]
    targets: Vec<String>,
    /// Write one JSON array, including failed selections, to stdout.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    opts: InspectOpts,
}

impl CheckOpts {
    fn run(self, repo: &Path) -> Result<(), String> {
        let mut settings = self.opts.settings();
        settings.offline = self.verify_cache;
        settings.distfiles = self.distfiles;
        let arches = if self.all_targets {
            apkg_build::architectures().map(str::to_owned).collect()
        } else {
            self.targets
        };
        if !self.json
            && !self.all_versions
            && arches.is_empty()
            && let Some(pkg) = &self.package
        {
            inspect::check(repo, pkg, &settings)?;
            info!("{pkg} passed local checks");
            return Ok(());
        }
        let mut matrix = Vec::new();
        if arches.is_empty() {
            matrix.push(settings);
        } else {
            for arch in arches {
                let mut s = settings.clone();
                s.arch = Settings::new(&arch).arch;
                if !matrix.iter().any(|prev| prev.arch == s.arch) {
                    matrix.push(s);
                }
            }
        }
        let rows = inspect::check_many(repo, self.package.as_deref(), &matrix, self.all_versions)?;
        if self.json {
            json_stdout(&rows, false)?;
        }
        let mut failed = 0;
        for row in &rows {
            if let Some(error) = &row.error {
                if !self.json {
                    info!(
                        "{} {} ({}): {error}",
                        row.package,
                        row.version.as_deref().unwrap_or("default"),
                        row.target
                    );
                }
                failed += 1;
            }
        }
        if failed > 0 {
            return Err(format!("{failed} of {} local checks failed", rows.len()));
        }
        info!("{} local checks passed", rows.len());
        Ok(())
    }
}

impl InspectOpts {
    fn settings(&self) -> Settings {
        let mut s = self.target.settings();
        s.prefer_script = self.script;
        s.strict = self.strict;
        s
    }
}

#[derive(Args)]
struct BuildOpts {
    #[command(flatten)]
    target: TargetOpts,
    /// Require the .sh script even if a declarative recipe exists.
    #[arg(long)]
    script: bool,
    /// Keep the build's disk image afterwards.
    #[arg(long)]
    keep: bool,
    /// Use only cached packages, bootstrap layers and sources. Limit the guest to loopback.
    #[arg(long)]
    offline: bool,
    /// Guest memory ceiling in GiB.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=(u64::MAX >> 30)))]
    mem: Option<u64>,
    /// Scripts: on failure, open a shell in the sandbox (DEBUG=1).
    #[arg(long)]
    debug: bool,
    /// Where packages are written [env: APKG_OUT] (default /tmp/apkg).
    #[arg(long)]
    out_dir: Option<PathBuf>,
    /// Where build disks are made [env: APKG_BUILD_DIR] (default ~/.cache/apkg-build/build).
    #[arg(long)]
    build_dir: Option<PathBuf>,
    /// Maximum sparse build disk size in GiB (default 128).
    #[arg(long, value_name = "GIB", value_parser = clap::value_parser!(u64).range(1..16384))]
    disk_size: Option<u64>,
}

impl BuildOpts {
    fn settings(&self) -> Settings {
        let mut s = self.target.settings();
        s.prefer_script = self.script;
        if let Some(d) = &self.out_dir {
            s.out_dir.clone_from(d);
        }
        if let Some(d) = &self.build_dir {
            s.build_root.clone_from(d);
        }
        if let Some(g) = self.disk_size {
            s.disk_size = g << 30;
        }
        s.keep = self.keep;
        s.offline = self.offline;
        s.mem_gb = self.mem;
        s.debug = self.debug;

        s
    }
}

fn run_conversion(repo: &Path, opts: ConvertOpts, migrate: bool) -> Result<(), String> {
    let mut options = convert::Options::default();
    options.dry_run = opts.dry_run;
    options.force = opts.force;
    options.out_dir = opts.out_dir;
    if let Some(name) = opts.package {
        let pkg = Package::find(repo, &name)?;
        return if migrate {
            convert::migrate_package_with(&pkg, options)
        } else {
            convert::convert_package_with(&pkg, options)
        };
    }
    let (ok, failed) = if migrate {
        convert::migrate_all_with(repo, options)
    } else {
        convert::convert_all_with(repo, options)
    };
    if failed != 0 {
        return Err(format!("{ok} packages succeeded, {failed} failed"));
    }
    info!("Processed {ok} packages");
    Ok(())
}

fn run(cmd: Cmd) -> Result<i32, String> {
    if let Cmd::Targets { arch, port, json } = cmd {
        let targets = if let Some(port) = port {
            vec![Settings::for_port(port).target_info()?]
        } else if let Some(arch) = arch {
            vec![Settings::new(&arch).target_info()?]
        } else {
            apkg_build::architectures()
                .map(|name| Settings::new(name).target_info())
                .collect::<Result<Vec<_>, _>>()?
        };
        if json {
            json_stdout(&targets, true)?;
        } else {
            stdout(|out| {
                for t in &targets {
                    writeln!(
                        out,
                        "{}  {} bit  {}  {}",
                        t.platform,
                        t.bits,
                        t.chost,
                        if t.bootstrap_only {
                            "bootstrap or unsigned root"
                        } else {
                            "Azusa, bootstrap or unsigned root"
                        }
                    )?;
                    writeln!(
                        out,
                        "  ABI {}  seed {}  loader /{}/{}",
                        t.abi, t.seed_platform, t.libdir, t.loader
                    )?;
                    if !t.aliases.is_empty() {
                        writeln!(out, "  Aliases  {}", t.aliases.join(", "))?;
                    }
                    if !t.gcc_options.is_empty() {
                        writeln!(out, "  GCC  {}", t.gcc_options.join(" "))?;
                    }
                }
                Ok(())
            })?;
        }
        return Ok(0);
    }
    if let Cmd::Archive(opts) = cmd {
        return opts.run();
    }
    if let Cmd::Compare(opts) = cmd {
        return opts.run();
    }
    if let Cmd::Bootstrap(opts) = cmd {
        return opts.run();
    }
    if let Cmd::Shell {
        package: None,
        opts,
    } = &cmd
        && opts.target.unsigned_root
    {
        let settings = opts.settings();
        let repo = if std::env::var_os("APKG_RECIPES").is_some() {
            repo::ensure_with_offline(true)?
        } else {
            let dir = settings.cache_dir.join("empty-recipes");
            std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            dir
        };
        return apkg_build::shell(&repo, None, &settings);
    }
    let local_only = match &cmd {
        Cmd::Build { opts, .. } | Cmd::Shell { opts, .. } => opts.offline,
        Cmd::Check(_) | Cmd::Plan { .. } => true,
        Cmd::Fetch { offline, .. } => *offline,
        Cmd::Outdated { offline, .. } => *offline,
        Cmd::Convert(opts) | Cmd::Migrate(opts) => opts.dry_run,
        _ => false,
    };
    let repo = repo::ensure_with_offline(local_only)?;
    match cmd {
        Cmd::Bootstrap(_) | Cmd::Archive(_) | Cmd::Compare(_) | Cmd::Targets { .. } => {
            unreachable!()
        }
        Cmd::Update => repo::update()?,
        Cmd::Build {
            package,
            opts,
            strict,
            allow_empty,
            distfiles,
            upload_sources,
        } => {
            info!("Using repository found in {}", repo.display());
            let mut settings = opts.settings();
            settings.strict = strict;
            settings.allow_empty = allow_empty;
            settings.distfiles = distfiles;
            settings.upload_sources = upload_sources;
            let out = apkg_build::build_package(&repo, &package, &settings)
                .map_err(|e| format!("build failed: {e}"))?;
            for path in out {
                info!("Package: {}", path.display());
            }
        }
        Cmd::Check(opts) => opts.run(&repo)?,
        Cmd::Fetch {
            package,
            target,
            offline,
            strict,
            distfiles,
            export_dir,
            json,
        } => {
            let mut settings = target.settings();
            settings.offline = offline;
            settings.strict = strict;
            settings.distfiles = distfiles;
            let files = apkg_build::fetch_sources(&repo, &package, &settings)?;
            report_sources(files, export_dir, json, settings.jobs)?;
        }
        Cmd::Plan {
            package,
            opts,
            json,
        } => {
            let settings = opts.settings();
            if json {
                let preview = inspect::preview(&repo, &package, &settings)?;
                json_stdout(&preview, true)?;
            } else {
                let plan = inspect::plan(&repo, &package, &settings)?;
                stdout(|out| writeln!(out, "{plan}"))?;
            }
        }
        Cmd::RefreshHashes { package, target } => {
            apkg_build::refresh_hashes(&repo, &package, &target.settings())?;
        }
        Cmd::Shell { package, opts } => {
            return apkg_build::shell(&repo, package.as_deref(), &opts.settings());
        }
        Cmd::Convert(opts) => run_conversion(&repo, opts, false)?,
        Cmd::Migrate(opts) => run_conversion(&repo, opts, true)?,
        Cmd::Outdated {
            filters,
            offline,
            max_age,
            fail_on_outdated,
            json,
        } => {
            let mut options = repology::Options::default();
            options.offline = offline;
            options.json = json;
            options.max_age = max_age;
            if repology::run_count(&repo, &filters, options)? != 0 && fail_on_outdated {
                return Ok(3);
            }
        }
    }
    Ok(0)
}

fn main() -> ExitCode {
    match run(Cli::parse().cmd) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            info!("{e}");
            ExitCode::FAILURE
        }
    }
}
