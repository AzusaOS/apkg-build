# apkg-build

A package build system for [Azusa OS](https://github.com/AzusaOS). It builds
software from the [azusa-opensource-recipes](https://github.com/AzusaOS/azusa-opensource-recipes)
repository into SquashFS packages for the Azusa package manager.

Builds run in [nixvm](https://crates.io/crates/nixvm). It emulates Linux
syscalls and runs guest binaries with KVM on supported x86-64 Linux hosts or
a software CPU elsewhere. The default root comes from signed Azusa packages
fetched on demand. No guest kernel, container runtime or root access is
required.

> **Version note** — This guide follows `master`. Multi-architecture bootstrap,
> custom ports and `bootstrap freeze` shipped in 0.6.0. Build from source for
> features added since 0.6.3, including bulk checks, `fetch` and bootstrap status.

## Features

- Build shell scripts, declarative `build.toml` recipes and legacy YAML recipes.
- Use autoconf, CMake, Meson, Make, Python, Perl, waf or shell hooks.
- Inspect the selected build, review conversions and verify source digests.
- Build on AzusaOS for amd64, arm64 and 386.
- [Bootstrap a toolchain](#three-stage-bootstrap) for those targets, 32-bit
  ARM or a new compatible port without an Azusa database or recipes checkout.
- Produce root-owned SquashFS packages split into core, libs, dev, doc,
  fonts and modules, using `SOURCE_DATE_EPOCH` from the selected recipe.

## Installation

[Releases](https://github.com/AzusaOS/apkg-build/releases) carry static,
libc-free [fullrust](https://github.com/KarpelesLab/fullrust) binaries for
x86-64, aarch64, i686 and armv7 Linux. Download the archive for your host.
Git on the host is needed for cloning, updating and reading commit times.
You can also point `APKG_RECIPES` at a local tree without Git. In that case
the builder falls back to file modification times.

```bash
v=v0.6.3  # the release to install
curl -fL "https://github.com/AzusaOS/apkg-build/releases/download/$v/apkg-build-$v-linux-x86_64.tar.gz" | tar xz
./apkg-build --version
```

Source installations require Rust 1.95 or newer.

```bash
cargo install --locked apkg-build
# To use the code in this checkout
cargo install --locked --path .
```

Use release mode for real builds. Unoptimized syscall emulation can be
several times slower.

### As a library

Disable the default `cli` feature to use the builder without clap.

```toml
apkg-build = { version = "0.6", default-features = false }
```

```rust
use apkg_build::{Settings, build_package, repo};

let recipes = repo::ensure()?;
let mut settings = Settings::new("amd64");
settings.jobs = Some(8);
let packages = build_package(&recipes, "sys-libs/zlib", &settings)?;
```

See [docs.rs](https://docs.rs/apkg-build) for the modules (recipes, the
sandbox, conversion, Repology). On `master`, `inspect::check` and
`inspect::plan` take the same repository, name and settings as `build_package`.
Use `repo::ensure_with_offline(true)` when locating a checkout for an offline
build. `Settings::offline` controls the build itself. For `inspect::check`
and `inspect::check_many`, setting it also verifies static downloads
locally, like `check --verify-cache`.

## Releases

[release-plz](https://release-plz.dev) keeps a release PR open on `master`
with the next version and its changelog. Merging it publishes the crate to
crates.io, tags the release and attaches binaries and `SHA256SUMS` after
all four archives are present
(`.github/workflows/release-binaries.yml`).

## Usage

```bash
apkg-build bootstrap --dry-run            # preview the standalone three-stage build
apkg-build bootstrap export -o base.toml  # save this binary's pinned manifest
apkg-build bootstrap freeze --check       # compare embedded pins with local recipes
apkg-build bootstrap export --extended -o extended.toml  # add libxcrypt, Texinfo and gettext
apkg-build compare ./base/stage2 ./base/stage3  # compare two sets of packages
apkg-build update                         # git pull the recipes repository
apkg-build build zlib                     # by name...
apkg-build build sys-libs/zlib            # ...or category/name
apkg-build build -V 1.3.1 sys-libs/zlib  # a specific version
apkg-build build --arch arm64 sys-libs/zlib
apkg-build build --script sys-libs/zlib   # use the .sh even if there's a build.toml
apkg-build shell sys-libs/zlib            # interactive shell in the build sandbox
apkg-build outdated sys-libs/ jq          # compare with upstream (Repology)
apkg-build outdated --offline --json jq   # use the local 24-hour cache
apkg-build outdated --fail-on-outdated --max-age 3600 sys-libs/
apkg-build check sys-libs/zlib
apkg-build plan --arch arm64 sys-libs/zlib
apkg-build convert --dry-run sys-apps/sed
apkg-build migrate --out-dir ./review     # write review copies for all YAML packages
```

### Inspect a recipe locally

`check` and `plan` use an existing checkout. Neither starts a VM, runs recipe
scripts, downloads sources or writes files. Both accept `-V`, `--arch`,
`--bootstrap[=IMAGE]`, `--bootstrap-pkg`, `--unsigned`, `--unsigned-root`,
`-j`, `--script` and `--strict`. A plan shows the requested guest inputs.
It does not mount images or check which tools they contain.

`check` validates the selected version, build rule, engine, options, metadata,
environment assignments, static source names and patch paths. `plan` also
prints the selected variables, sources, patches, imports, hooks and engine
commands. It leaves extraction-dependent paths symbolic. Scripts receive
selection and readability checks only. Auto-detection, dynamic sources, hook
effects and actual archive contents require a build.

```bash
apkg-build check --all
apkg-build check sys-libs/zlib --all-versions --targets amd64,arm64
apkg-build check --all --all-versions --all-targets --bootstrap -j4 --json > checks.json
```

`--all` visits the [bulk categories](#recipe-repository), skipping directories
with no recipe. `--all-versions` visits distinct listed and stable versions
or each script revision in version order. With `--script --all` only packages
with matching scripts are considered. A wildcard rule without a version
list still needs `-V`. Use `--bootstrap` or `--unsigned-root` to inspect the
32-bit ARM targets. Architecture aliases are deduplicated in command-line order.

Use `check --all -j4` to check up to four packages concurrently. The
default is one worker and the limit is 16. Results stay in package, version
and target order, including errors. For a bulk `--verify-cache` run each
worker checks its package's downloads sequentially. A single package can
instead split workers across files. The requested `-j` still determines
`NPROC` in recipe variables.

`check --json` writes an array even for a single check. Entries give the
package, version, target, root and error (`null` on success). Successful
rows include the recipe, engine, matching rule, expanded sources and file
metadata, deferred source scripts, imports, options, outputs and patches.
Checks continue after individual failures and return status 1 if any failed.
The Rust API exposes the same rows through `inspect::check_many`.

`plan --json PACKAGE` produces one object with the selected inputs, initial
`variables`, filtered `instructions`, ordered engine `steps` and `finalization`.
Each step has a `phase` and `kind`. Run steps carry a working directory
`dir` and an `argv` array that preserves argument boundaries. Hook steps
carry `scripts`. For `auto` and raw scripts, the engine steps are empty.
This is also available as `inspect::preview`.

```bash
apkg-build plan --json sys-libs/zlib | jq '.steps[] | select(.kind == "run") | .argv'
```

Invalid arguments exit with status 2. A failed command exits with status 1.
Bulk conversion reports failures even when other packages succeed. `outdated`
reports unknown upstream versions separately and fails on query errors.
It caches Repology results for 24 hours in the checkout's `.repology_cache.json`.
Change the age limit with `--max-age SECONDS`. Zero requests fresh results.
`--offline` fails on missing or expired entries and cannot force a refresh.
`--fail-on-outdated` returns exit status 3 after a successful report with
at least one newer upstream version. A failed query still returns 1.
Overlapping runs merge their cache updates. If the cache is malformed,
the command warns and leaves the file in place for inspection.

`--json` prints one array
with `package`, `local`, `upstream` and `status` (`current`, `ahead`, `outdated`,
`not_found` or `error`). A missing upstream version is `null`. Failed queries
also include an `error` message. Rust callers can use `repology::compare`
for the same rows without printing a report. Invalid local
recipes and filters matching no packages fail before any queries. An old
script never substitutes for a broken declarative recipe.
An interactive shell returns the guest's exit status.

An unnamed `shell --unsigned-root` opens the local checkout specified by
`APKG_RECIPES`. Without that variable it uses an empty recipe directory
so a standalone seed needs no checkout. Neither case clones a repository.

### Build options

| Option | Description |
|--------|-------------|
| `-V`, `--pkg-version` | Version to build (default: the latest) |
| `--arch` | [Built-in target](#architectures), defaulting to the host architecture |
| `--port FILE` | [New package architecture](bootstrap/README.md#defining-a-new-port) for a compatible guest ABI. Choose either `--arch` or `--port`. |
| `--script` | Build from the `.sh` script even when there is a `build.toml` |
| `--keep` | Keep the build's disk image afterwards, failed or not (its path is printed) |
| `--offline` | Require local inputs and restrict the guest to loopback |
| `--distfiles DIR` | Check this read-only source directory before the cache. Supplied files require a strong recorded digest |
| `--allow-empty` | Allow an intentional job with no packages. Incompatible with strict mode |
| `--strict` | Require strong source hashes and declared subpackages for a declarative build |
| `--upload-sources` | Mirror verified fallback downloads to Azusa S3 using the host AWS CLI |
| `-j`, `--jobs` | Guest CPUs, defaulting to host parallelism. The VM, `NPROC` and build commands use the same count between 1 and 256. |
| `--mem` | Guest memory ceiling in GiB |
| `--source-date-epoch SECONDS` | Set the initial `SOURCE_DATE_EPOCH` for an ordinary build, plan or shell |
| `--debug` | Scripts: open a shell in the sandbox when the build fails (`DEBUG=1`) |
| `--out-dir` | Where packages go (`$APKG_OUT`, default `/tmp/apkg`) |
| `--build-dir` | Where the builds' disk images go (`$APKG_BUILD_DIR`, default `~/.cache/apkg-build/build`) |
| `--disk-size GIB` | The most a build can write (default 128): the image is sparse, so it takes only what's written |
| `--bootstrap[=IMAGE]` | Build on a distribution's root instead of AzusaOS's, without apkg (see [Bootstrap Mode](#bootstrap-mode)); `IMAGE` is `debian` (the default), `alpine` or a registry reference |
| `--bootstrap-pkg NAME` | Install an extra distribution package with the tools. Requires `--bootstrap` and can be repeated |
| `--unsigned PATH` | An unsigned package (`<name>.<os>.<arch>.squashfs`) or a directory of them, served in `/pkg/main` over the repository's, to build against packages not released yet; repeatable |
| `--unsigned-root` | Use only the packages passed with `--unsigned` for the entire guest. Incompatible with `--bootstrap`. |

When running a regular build as root with an existing `/var/lib/apkg/unsigned/`, the builder
also publishes a copy there for the local daemon. Publication is best effort.
An identical source and destination file is left in place.

Unsigned packages also answer apkg's queries as the repository's do: the
paths they provide (`apkg-ctl provides lib64/libz.so.1`, `apkg-ctl ls`) list
them, and their newest version is the current one. In the sandbox,
`/pkg/main` is the package tree overlaid with the build's own output, which
doesn't pass these queries on: the bare tree is also mounted read-only at
`/pkg/.main-ro`, Azusa's fallback for them.

## Recipe Repository

Bulk operations skip hidden directories and the `common`, `azusa`,
`cross-arm64` and `cross-mingw32` categories. Name packages explicitly to
work on them. `outdated` accepts a category filter such as `azusa/` too.

The repository is used from `$APKG_RECIPES`, `~/apkg-recipes` or
`~/projects/apkg-recipes`, and otherwise cloned to `~/.cache/apkg-recipes`.
`XDG_CACHE_HOME` overrides `~/.cache` for both checkout and build caches.
Online builds can clone a missing checkout. Run `apkg-build update` to
explicitly clone or update it.

Each package is a directory:

```
category/package-name/
├── build.toml       # declarative recipe, or...
├── name-1.2.3.sh    # ...build scripts, one per version
├── metadata.toml    # download sizes & hashes (maintained by builds)
├── azusa.yaml       # optional package metadata
└── files/           # patches and other files
```

Selection prefers `build.toml`, then `build.yaml`, then a script.
`--script` requires a matching script. The default declarative version is
the greatest entry in `versions.list`, falling back to `versions.stable`
when the list is empty. Pre-releases such as `1.0-rc1` sort before `1.0`,
and `1.0-r2` sorts before `1.0-r10`. `outdated` prefers `stable` when set.
`-V` can select an unlisted version if a `[[build]]` rule matches. The
first matching rule wins and a missing rule is an error.

## The Build Sandbox

Each build gets a separate VM state directory and a sparse ext4 disk
(`<package>-<version>.<arch>.<run>.ext4`) made with
[fstool](https://crates.io/crates/fstool). `--keep` retains that disk on
success or failure and reports its path. Later builds use fresh paths.
The host downloads sources, maintains recipe metadata and exports completed
archives by atomic replacement. The guest sees a temporary, in-memory
overlay of the recipe checkout. Files created, edited or removed there
remain visible across commands and hooks in the same build. The overlay
is discarded when the build or shell ends, including with `--keep`.
Use `$WORKDIR` and `$T` on the build disk for large intermediate files.

| Guest path | What it is |
|------------|------------|
| `/` | A writable root, initialized by Azusa's `makeroot.sh`, its changes on the build's disk |
| `/pkg/main` | The signed Azusa package tree (cached in `~/.nixvm/apkg`), under a writable overlay on the build's disk; on an AzusaOS host, the host's own `/pkg/main` for its architecture (`NIXVM_HOST_PKG=0` to use the index instead) |
| `/build` | The build directory, on the build's disk |
| `/tmp/apkg` | Where packages are written, on the build's disk (copied to `--out-dir` after) |
| `/root/azusa-opensource-recipes` | The recipes repository, read from the host (changes made there are discarded) |

Within its image the guest is root. Files keep their guest owners and modes.
`/build/bin` leads `PATH` and provides a no-op `ldconfig` so an install step
cannot trigger an expensive scan of every package's library directories.
Use `NIXVM_CACHE` to relocate the Azusa cache to `$NIXVM_CACHE/apkg`.

### Offline builds

```bash
apkg-build fetch sys-libs/zlib
apkg-build fetch --offline --json sys-libs/zlib
apkg-build fetch --offline --export-dir /mnt/sources sys-libs/zlib
apkg-build check --verify-cache --targets amd64,arm64 sys-libs/zlib
apkg-build build --offline --distfiles /mnt/sources sys-libs/zlib
```

`fetch` obtains a declarative recipe's static files without a guest or
extraction. Online it records hashes after all downloads succeed, like a
build. `--strict` requires strong recorded hashes and declared outputs.
Neither strict nor offline fetches edit the checkout. `--json` lists the
verified files, paths, sizes and digests. Read-only fetches compute
SHA-256 and verify every recorded supported digest. They report `added`
only when the metadata includes it. `check --verify-cache` performs
the same offline source checks for each selected recipe. Both accept
`--distfiles DIR`. Missing files fall back to the cache. A supplied file
with an incorrect hash fails immediately.

For recipes with multiple sources use `fetch -j4` or
`check --verify-cache -j4` to process up to four files at once.
The default is one and the limit is 16. PyPI filenames are resolved
first, and the results stay in recipe order. A failed parallel fetch can
warm the cache for other inputs. Recipe metadata is updated only after
all files pass verification.

`--export-dir DIR` copies verified files under their recipe filenames.
It also works with `bootstrap --fetch-only`. Each copy is checked before
it appears at the destination. Repeating the command reuses matching
files and refuses to replace mismatched ones. Use a filesystem supporting
hard links for the export directory. With `--json` the paths refer to
the exported copies. The Rust API provides `export_distfiles` for the
results of `fetch_sources` and `stages::Manifest::fetch_sources`.
`-j` also controls parallel exports for both commands. In Rust use
`export_distfiles_with_jobs(&files, dir, jobs)` for the same behavior.

These commands reject raw scripts, `source_script` and Git checkouts
because they cannot verify the entire download list as local files. They
do not test guest tools, imports or downloads performed by hooks.

Prepare the checkout, packages, source files and any bootstrap tools online
first. Run the same build with `--offline` to reuse them. The builder limits
guest networking to loopback, skips host daemon lookups and refuses missing inputs.
An offline shell follows the same network rules. Script downloads and Git
checkouts that need a network connection cannot work offline.

On an Azusa host, an online guest can use packages directly from the host
daemon. This leaves the offline index cache cold. Force an online build
through the index, then reuse the same `NIXVM_CACHE`, target and checkout.

```bash
NIXVM_HOST_PKG=0 apkg-build build --arch amd64 sys-libs/zlib
apkg-build build --arch amd64 --offline sys-libs/zlib
```

For bootstrap, use the same image, target and list of `--bootstrap-pkg`
values when warming the cache. A floating registry tag must previously have
been resolved online. Prefer a digest when repeatability matters.

```bash
apkg-build bootstrap --prepare-only --arch amd64 --bootstrap-pkg jq
apkg-build bootstrap --prepare-only --arch amd64 --bootstrap-pkg jq --offline --json
apkg-build build --bootstrap --arch amd64 --bootstrap-pkg jq --offline sys-libs/zlib
```

`--prepare-only` prepares the distribution and tools without a recipes
checkout. Use `--image` for the equivalent of `build --bootstrap=IMAGE`.
Fetch recipe sources separately. The offline command checks both cached
layers and reports the platform image digest and local paths. The Rust
equivalent is `Settings::prepare_bootstrap()`.

## Three-stage bootstrap

The experimental `bootstrap` command builds a base system without an Azusa
database, signed packages or a recipes checkout. It uses the
[embedded package list](bootstrap/base.toml) and emits unsigned SquashFS
packages into a new workspace. It never publishes to the local daemon.
The [amd64 verification run](bootstrap/README.md) completed all 90 jobs.
Rebuilding the 30 recipes once more from stage 3 reproduced all 34
archives byte for byte on that target.

Versions, source URLs, sizes and SHA-256 checksums come from a snapshot
of `apkg-recipes`. Use [`bootstrap freeze`](bootstrap/README.md#refreshing-from-apkg-recipes)
to refresh it from a local checkout. A normal run always uses the snapshot
embedded at compile time or the file selected with `--manifest`.

```bash
cargo build --release --locked
target/release/apkg-build bootstrap --arch arm --dry-run
target/release/apkg-build bootstrap --arch arm -j4 --out-dir ./bootstrap-out
```

| Stage | Build environment |
|-------|-------------------|
| 1 | A pinned Debian image with build tools, or a complete unsigned seed. Each recipe can also use earlier outputs in this stage. |
| 2 | Only the complete unsigned stage 1 package set, mounted read-only. |
| 3 | Only the complete unsigned stage 2 package set, mounted read-only. |

Each pass rebuilds the same list, including zlib, Linux userspace headers,
glibc, binutils, GCC with C and C++, and tools for running recipes and
creating packages. Each stage must compile and run test programs from its
own packages before the next starts. Stages 2 and 3 run offline. The
result is a build environment. A boot kernel and a full desktop system
are outside this package list.

Stage 1 normally runs in order. To rebuild multiple packages at a time in
stages 2 and 3, use `--package-jobs 3 -j4` for three guests with four CPUs
each. The default is one guest. With a complete unsigned toolchain,
[`--fixed-seed`](bootstrap/README.md#rebuilding-from-a-fixed-seed) lets
stage 1 use the same parallel workers. To rebuild manuals, translations and Python's
optional `_crypt` module, see the [extended toolchain](bootstrap/README.md#extended-toolchain).

Use `--through 1` or `--through 2` to stop after a stage, or `--max-builds 5`
to pause after five new package builds. Continue an interrupted
run with the same options and `--resume`. It verifies completed packages
against `bootstrap.json` and restarts the first unfinished package.
Use `bootstrap --status` for a snapshot. Add `--watch` to follow changes
until the writer stops or `--watch 10 --json` for one JSON object per
observed change, polling every ten seconds.
The JSON includes package versions, build times, recipe and archive digests
and the stages that passed the manifest's guest checks. Add `--json` to
`--verify-only` for the same report with freshly checked archive hashes.
After the writer stops, `bootstrap --verify-only` checks the recorded
inputs and archive hashes offline. Add `-j4` to hash up to four files at
once. For an unfinished stage, use `--verify-only --allow-partial` to check
the saved jobs. See the [checkpoint guide](bootstrap/README.md#stopping-and-continuing)
for how this differs from guest verification.
For a standalone unsigned toolchain, `bootstrap --test-root 3 --unsigned DIR`
runs the manifest's stage 3 guest checks without a checkpoint.
Choose a new output directory for an independent run.

```bash
target/release/apkg-build bootstrap --arch arm --out-dir ./bootstrap-out --resume -j4
APKG_RECIPES="$PWD/bootstrap-out/.recipes" target/release/apkg-build shell \
    --arch arm --offline --unsigned-root --unsigned ./bootstrap-out/stage3
target/release/apkg-build bootstrap --arch arm --unsigned-root --unsigned ./bootstrap-out/stage3 \
    --offline --distfiles ./distfiles --out-dir ./next-run -j8
```

See the [bootstrap guide](bootstrap/README.md) for source preparation,
seed requirements, verification status, the short KVM test and custom manifests.

## Bootstrap Mode

`--bootstrap` builds without AzusaOS's package tree: to start a new
architecture, or to rebuild a critical package while apkg or the package is
broken. The build runs on a stock distribution root pulled from a container
registry. The default is Debian 13 pinned by digest. The bare flag may
come before or after the package name. Specify other images with an equals
sign, for example `--bootstrap=alpine` or `--bootstrap=debian:13`.

```bash
apkg-build build sys-libs/zlib --bootstrap
apkg-build build media-libs/libpng --bootstrap --unsigned /tmp/apkg   # against the zlib just built
apkg-build shell --bootstrap
```

- **Tools.** The first time an image is used for an architecture, its
  compilers and build tools (`build-essential`, autotools, cmake, meson, perl,
  python, squashfs-tools, patchelf and so on) are installed with its package
  manager (apt or apk). They're kept as a layer of their own in
  `~/.cache/apkg-build/bootstrap`, so later builds start right away; the root
  image is in `~/.cache/apkg-build/images`.
- **`/pkg/main`** holds only the `--unsigned` packages, each mounted read-only
  under its name and apkg's version-less names (`sys-libs.zlib.libs`,
  `sys-libs.zlib.libs.linux.amd64`). Version prefixes select the newest
  matching version, so `1.10` takes precedence over `1.9`. The OS and CPU
  components can be `any`, as in `linux.any` and `any.any`. At equal versions
  the exact platform wins, followed by an OS match, a CPU match and
  `any.any`. Use fully qualified names for portable images in an Azusa
  guest, where apkg handles lookup. Repeated filenames are errors and
  packages for incompatible platforms are skipped. Pass an earlier
  build's output directory as `--unsigned` to make it available. These local
  packages carry no signature verification.
- **Unsigned roots.** Global paths such as `/bin` use the same newest
  version as the unqualified package alias. Older versions remain available
  by their explicit paths. Shared directories merge recursively. Directories
  take precedence over files, real files over symlinks and otherwise the
  first package wins (argument order, sorted by filename within a directory).
  A current package with `.skipsymlinks` contributes no global paths.
- **Shim.** Recipes and the build steps expect some Azusa paths. Bootstrap mode
  points them at the distribution's files when no unsigned package provides
  them: `azusa.symlinks.core` (its pkg-config files, unsigned packages' first,
  and aclocal), gnuconfig, patchelf and ldconfig. It also links the toolchain
  under Azusa's `CHOST` names (`x86_64-pc-linux-gnu-gcc`…) and makes `/bin/sh`
  bash.
- **What you get.** The packages have Azusa's layout, but their programs link
  against the distribution's libraries where no unsigned package provided
  them. They're a first stage, to be rebuilt normally once the Azusa packages
  they need exist.

Use `--arch arm` for 32-bit ARMv7 hard float. The live arm64 package tree
remains available through ordinary `--arch arm64` builds. The initial ARM
distribution tool installation can be slow under emulation. A complete
unsigned seed skips that installation. See the [bootstrap guide](bootstrap/README.md).

## build.toml Format

```toml
[versions]
list = ["1.0.0", "1.1.0", "1.2.0"]
stable = "1.2.0"

[[build]]
version = "1.*"                 # the first matching glob wins
# outputs = ["core", "libs", "dev", "doc"]  # declare the actual set for this rule
source = [
  "https://example.com/pkg-${PV}.tar.gz",
  "https://example.com/extra.zip -> extra.zip",   # save under another name
]
source_script = []              # shell snippets printing more source URLs
patches = ["001-fix-build.patch", "gcc15/*.patch"]   # paths under files/, globs allowed
engine = "autoconf"             # see Build Engines; auto/empty to detect
options = ["autoreconf"]        # see the engines and Options below
arguments = ["--enable-shared", "--disable-static"]   # configure arguments
compile_args = []               # extra make/ninja arguments (targets, VAR=value)
install_args = []               # extra install arguments; a target replaces `install`
env = [
  "CFLAGS=-O2",
  "CXXFLAGS=${CXXFLAGS} -include cstdint",
  "S=${WORKDIR}/custom-dir",    # override the source directory
]
import = [
  "sys-libs/zlib:1.2",          # package (optionally a version prefix)
  "libpng",                     # or a pkg-config name, an absolute path, X
]

# hooks: shell, see below
prepare = []                    # in $S, after patches and imports, before the engine
configure_pre = []
configure_post = []
compile_pre = []
script = ""                     # the build itself, for engine none
compile_post = []
install_pre = []
install_post = []

# archive, load the packages into the sandbox's /pkg/main, run post_load,
# and archive again
archive_load = false
post_load = []
```

The builder downloads and extracts sources, applies patches, imports
dependencies, applies `env`, runs `prepare`, runs the engine with its hooks,
then fixes ELF interpreters, organizes files and archives the result.
`env` is also evaluated before downloading so the source URLs can use it.

### Sources

Downloads go into `$WORKDIR`. `$S` defaults to the first directory extracted
or to `$WORKDIR` when there is none. A failed extraction fails the build.
Use `no_extract` when the recipe handles the archives itself.

- Use a URL or `URL -> filename`. Give each source a distinct filename.
- `pypi` or `pypi:name` selects the project's source release at `$PV`,
  with `$PN` as the default project.
- `git+URL#ref` delegates a tag, branch or commit checkout with submodules to
  `fetchgit`. These checkouts have no archive digest and are rejected in
  strict and offline modes.

```toml
source = ["pypi"]
# Alternative for a Git source
# source = ["git+https://github.com/google/snappy.git#${PV}"]
```

### Source verification and recovery

Normally the host tries the local cache, the Azusa source mirror, the
upstream URL and then Gentoo mirrors. Each file is checked against its
recorded size and supported digests. For an unknown file the first
successful download establishes the size, SHA-1, SHA-256 and SHA3-256.
The builder merges new records into the checkout's `metadata.toml` or
`metadata.yaml` after the download and extraction phase. This can happen
even if a later compile fails. Review and commit those changes with the recipe.

The cache stores content under `~/.cache/apkg-build/distfiles/sha256/`.
First-use lookups also track the package, URL and filename. Legacy files
in `distfiles/` require a matching recorded hash. A corrupt entry triggers
an online retry. If all candidates disagree, check the upstream release
and the recorded digests before deliberately replacing them.

```bash
apkg-build refresh-hashes sys-libs/zlib
apkg-build check --strict sys-libs/zlib     # after declaring outputs in the recipe
apkg-build build --strict --offline sys-libs/zlib
```

Each `source_script` snippet runs in its own Bash process with `set -eo pipefail`
and prints one source per line. A failed snippet stops source discovery.

`refresh-hashes` fetches the selected version's files directly from upstream
and updates their records together. It bypasses cached content and mirrors.
Static URLs require no guest. A `source_script` runs in the selected guest
to produce the list. No extraction, compile, installation or upload follows.

`--strict` requires a SHA-256 or SHA3-256 digest for each declared download
and leaves metadata unchanged. Static sources are checked before VM startup.
Dynamic entries are checked as they are produced. Strict builds also require
`outputs` as described under [Output Structure](#output-structure). Raw
script builds are excluded. These checks cover the builder's source entries.
Local checks and builds validate the length and hexadecimal syntax of
every recorded `sha1`, `sha256` and `sha3-256` value, including secondary
hashes. `refresh-hashes` accepts malformed values so you can repair them.
Hooks and helper scripts can perform their own downloads when online.

Uploads are off by default. `--upload-sources` requires a recorded strong
digest and invokes `aws s3 cp` only for a verified upstream or Gentoo
fallback, targeting `s3://azusa-pkg/src/main/<category>/<name>/<file>`.
It conflicts with `--offline` and `--script`. An upload failure fails the build.
The cache records pending uploads by destination and content digest. Repeating
the build with `--upload-sources` retries the failed transfer after verifying
the cached file. Ordinary cache hits and builds without this flag never upload.

### Hooks

Each hook may be one multi-line string or a list of snippets. Each snippet
runs in a fresh Bash process with `set -eo pipefail` and the checkout's
`common/init.sh` helpers, including `apatch`, `aautoreconf`, `importpkg`,
`dobin`, `dosbin`, `doman`, `dodoc`, `makepkgconfig` and `inherit`.

The builder carries exported variables forward and expands engine arguments
after that phase's pre-hooks. For example, `compile_pre` can export a value
used by `compile_args`. The working directory and ordinary assignments stay
local to the snippet. The builder also records the shell helpers'
`SKIPSYMLINKS` and `KEEP_LA_FILES` flags for finalization.

```toml
prepare = [
  "sed -i -e 's/-Werror//' Makefile",
  "apatch \"$FILESDIR\"/extra.patch",
]
install_post = '''
dodoc README NEWS
ln -snf foo "${D}/pkg/main/${PKG}.core.${PVRF}/bin/bar"
'''
```

Hooks run in `$S`, except with cmake and meson (`$T`, the build directory)
and autoconf (`$T` for the compile and install hooks, the configure script's
directory for `configure_post`).

### Options

Use `script` only with `none` (the default when a script body is present),
and `post_load` only with `archive_load = true`. The Python, Perl and waf
helpers take `arguments` in a single call. Only Make, autoconf, CMake and
Meson accept `compile_args`, `install_args`, `serial` and `no_install`.
Omit `install_args` when skipping installation. The `none` engine runs
shell bodies and has no argument lists. For `auto`, the builder checks
engine-specific options after detection.

| Option | Effect |
|--------|--------|
| `autoreconf` | autoconf: run `aautoreconf` before configuring |
| `light` | autoconf: only `--prefix` (`doconflight`) |
| `213` | autoconf: no `--docdir` and `--localstatedir` (`doconf213`) |
| `build_in_tree` | autoconf: build in the configure script's directory, not `$T` |
| `serial` | no `-jN` for make/ninja |
| `no_install` | skip the engine's install command (install in hooks instead) |
| `no_fixelf` | don't fix ELF interpreters |
| `no_organize` | don't organize `$D` into core/libs/dev/doc |
| `no_extract` | leave downloaded archives intact in `$WORKDIR` |
| `keep_la_files` | preserve libtool `.la` files during organization |
| `skip_symlinks` | mark the packages as left out of the global symlinks (`skipsymlinks`) |

### Patches

Patch paths are relative to the package's `files/` directory.
Each component accepts `*`, `?` and bracket classes such as `[0-9]`.
For example, `gcc*/f?.patch` expands directories and files. Globs stop at
`/`. Matches within each entry are sorted in version order. A missing file
or empty match fails before the guest starts.

The guest applies each file in the source directory with `patch -Nt`,
trying `-p1`, `-p0` and `-p2` in order. A patch that fails all three fails
the build. Put version-specific patches in the matching `[[build]]` entry
or use a conditional such as `"PV:1.2.3?fix.patch"`.

The recipes repository is used as it is on disk, so patches not committed yet
are picked up.

### Conditionals

Build instruction lists, including `outputs` and hooks, are filtered before
recipe `env` assignments and hooks run. Prefix an entry with `VAR:pattern?`
to keep it when the variable matches, or `VAR!pattern?` to exclude a match.
A pattern is one or more globs separated by `|`.

```toml
arguments = [
  "ARCH:amd64?--enable-sse2",
  "ARCH:arm64?--enable-neon",
  "ARCH!amd64|arm64?--disable-asm",
  "PV:1.*?--with-legacy",
]
```

### Expansion

`source`, `import`, `env` values, `arguments`, `compile_args` and `install_args` are
expanded like shell words: `$VAR`, `${VAR}`, `${VAR:-default}`,
`${VAR:+alt}`, `${VAR%pat}`, `${VAR%%pat}`, `${VAR#pat}`, `${VAR##pat}`,
`${VAR/pat/rep}`, `${VAR//pat/rep}` and `${#VAR}`. Use `${PV:0:4}` for
the first four characters or `${PV:2}` to skip two. Substrings accept
decimal offsets (including `${PV: -2}`) and optional nonnegative lengths.
Use a shell hook for arithmetic or unsupported operators.

Source and import arguments see the initial recipe `env`. For example,
`env = ["LLVM_VERSION=16"]` and `import = ["sys-devel/lld:$LLVM_VERSION"]`
pass `sys-devel/lld:16` as a single argument. The final `env` is evaluated
after imports, so it can append to flags set by the helpers.

### Reviewing conversion and migration

```bash
apkg-build convert --dry-run sys-apps/sed
apkg-build convert --out-dir ./review
apkg-build migrate --dry-run
apkg-build migrate --out-dir ./review dev-libs/openssl
```

Both commands accept a single package or process the checkout in bulk.
`--dry-run` prints proposed TOML to stdout and reports conflicts, ignored
scripts, metadata changes and planned YAML removals on stderr. An existing
destination can be previewed even when writing would require `--force`.
`--out-dir DIR` writes just the generated files under `DIR/category/name/`
and keeps the originals active. It does not copy patches, scripts or helpers.

`convert` preserves scripts and leaves download metadata alone. Bulk
conversion skips packages with either build format, even with `--force`.
A named conversion can replace existing TOML with `--force`. Migrate an
active YAML recipe first, or use a separate review directory.

### Migrating from build.yaml

Legacy YAML uses a `versions` mapping, a `build` list of rules, and optional
`files` records. Separate `metadata.yaml` records take precedence over
embedded records with the same filename. Version strings preserve their
spelling, including bare `1.10`. Quote numbers in argument and option lists
when the original spelling matters. Unknown keys and duplicate aliases fail.

| Legacy field | TOML equivalent |
|---|---|
| `importpkg` | `import` |
| `pre_compile` | `compile_pre` |
| `makevars` | `arguments` with simple quoted assignments unwrapped |
| `inplace` in Make options | Omitted because Make already runs in `$S` |

An in-place `migrate` checks that both TOML representations read back
identically, writes metadata before switching the active recipe, then
removes the YAML originals. Existing destinations require `--force`.
Review the proposed metadata changes before replacing any hand-written
TOML. A successful migration preserves the typed data, while formatting
and YAML comments are lost.

## Shell Build Scripts

Scripts are named `{package}-{version}.sh` (a `-rN` revision suffix is
allowed) and run as they are: from their directory in the recipes repository,
with `common/init.sh` providing the helpers, exactly as the repository's own
`build.sh` runs them under bubblewrap.

```bash
#!/bin/sh
source "../../common/init.sh"

get https://example.com/${P}.tar.gz   # download and extract
acheck                                 # check the environment, cut the network

cd "${T}"
importpkg sys-libs/zlib               # dependencies
doconf --enable-shared                 # configure
make -j${NPROC}
make install DESTDIR="${D}"

finalize                               # fixelf, organize, archive
```

| Function | Description |
|----------|-------------|
| `get URL [filename]` | Download and extract source |
| `doconf [args]` | Run configure with standard paths |
| `doconflight [args]` | Run configure with minimal paths |
| `docmake [args]` | CMake build |
| `domeson [args]` | Meson build |
| `importpkg pkg...` | Import package dependencies |
| `apatch file...` | Apply patches |
| `aautoreconf` | Run autoreconf |
| `finalize` | Run fixelf, organize, archive |

`apkg-build convert` writes a `build.toml` from a package's scripts. A
script of the usual shape (downloads, patches, imports, exports, one
`doconf`/`docmake`/`domeson`/`perlsetup`/`pythonsetup`/
`python_do_standard_package`/`dowaf` call or a plain `make` and
`make install`, then `finalize`) becomes engine settings, with the commands
around the engine call as `prepare` and `install_post` hooks. Any other
script is kept whole: its leading downloads as `source`, the rest as the
`script` hook of engine `none`, which runs it with the same helpers and
variables. An older version whose script converts differently gets its own
`[[build]]` entry. Conversion keeps the newest revision for each upstream
version. The converter maps `mirror://debian/` and `mirror://sourceforge/`
downloads to HTTPS. Repeated `get` calls for the same filename, unknown
mirrors, shell operators, dynamic flags and explicit job limits can require
a hook. Review the generated recipe and compare its packages with a
`--script` build before switching.

## Build Engines

| Engine | Like the script's | Does |
|--------|-------------------|------|
| `autoconf` | `doconf` | `configure` (`$CONFPATH`, else `$S/configure`) in `$T`, `make`, `make install` |
| `cmake` | `docmake` | `cmake -G Ninja` in `$T` (`$CMAKE_ROOT`, else `$S`), `ninja`, `ninja install` |
| `meson` | `domeson` | `meson setup` in `$T` (`$MESON_ROOT`, else `$S`), `ninja`, `ninja install` |
| `make` | `make; make install` | in `$S`: `make <arguments>`, `make install DESTDIR=$D <arguments>` |
| `python` | `python_do_standard_package` | `pythonsetup <arguments>` in `$S`, for each Python; imports `sys-libs/llvm-libunwind`; archive only (no fixelf, organize) |
| `perl` | `perlsetup` | `perlsetup <arguments>` in `$S`, for each Perl |
| `waf` | `dowaf` | `dowaf <arguments>` |
| `none` | | the hooks and `script` only, in `$S` |

`compile_args` go to the compile command (`make`, `ninja`) and
`install_args` to the install command. A target such as `install-strip`
replaces `install`. An option operand such as `2` in `["-j", "2"]`
preserves the install target. For `python`,
`perl` and `waf`, configure, compile and install are one helper call: the
`_pre` hooks run before it and the `_post` hooks after.

autoconf passes the standard Azusa paths (`--prefix`, `--sysconfdir=/etc`,
`--localstatedir=/var`, `--host`/`--build`, `--includedir`, `--libdir`,
`--datarootdir`, `--mandir`, `--docdir`), as `doconf` does, and replaces
`config.sub`/`config.guess` with current ones first.

### Selecting Python and Perl runtimes

By default the helper in `common/python.sh` or `common/perl.sh` chooses
the active versions. To build a module for exact versions without editing
those helpers, set `runtimes` on the rule.

```toml
[[build]]
version = "*"
engine = "python"
source = ["pypi"]
outputs = ["mod"]
runtimes = ["3.11.8", "3.12.8"]
```

Use an explicit `python` or `perl` engine and list `mod` in `outputs`.
Versions have three numeric components and must be unique. They must
already be available in the guest. After `inherit`, the builder sets
`PYTHON_VERSIONS` or `PERL_VERSIONS` in the listed order. For Python
the last entry also becomes `PYTHON_LATEST`. Conditions that exclude
all selected runtimes are an error.

Each selected version must produce one matching `mod` archive. With
`engine = "perl"` and `outputs = ["mod", "doc"]` it must also produce
one `doc` archive. Missing, extra and unversioned runtime outputs fail the
build even without `--strict`. Omit `runtimes` to use the helper defaults.

### auto

With no `engine` (or `auto`), it is picked from the files in `$S`: cmake
(`CMakeLists.txt`), meson (`meson.build`), autoconf (`configure`), autoconf
with `autoreconf` (`configure.ac`), waf (`wscript`), perl (`Makefile.PL`),
python (`pyproject.toml`, `setup.py`), make (`Makefile`). A `script` and no
engine means `none`.

### From a script to build.toml

| In a script | In build.toml |
|-------------|---------------|
| `get URL [name]` | `source = ["URL"]` / `["URL -> name"]` |
| `fetchgit URL tag` | `source = ["git+URL#tag"]` |
| `python_do_standard_package` | `source = ["pypi"]`, `engine = "python"` |
| `apatch "$FILESDIR"/x.patch` | `patches = ["x.patch"]` |
| `importpkg a b` | `import = ["a", "b"]` |
| `export VAR=value` | `env = ["VAR=value"]` |
| `aautoreconf; doconf args` | `engine = "autoconf"`, `options = ["autoreconf"]`, `arguments = [...]` |
| `cd "$S"; doconf` | `options = ["build_in_tree"]` |
| `doconflight` / `doconf213` | `options = ["light"]` / `["213"]` |
| `docmake args` / `domeson args` | `engine = "cmake"` / `"meson"`, `arguments = [...]` |
| `make TARGET VAR=x; make install VAR=x DESTDIR="$D"` | `engine = "make"`, `arguments = ["VAR=x"]`, `compile_args = ["TARGET"]` |
| `sed -i …` before building | `prepare = [...]` |
| commands after `make install` | `install_post` |
| `case "$ARCH"` | conditionals (`"ARCH:arm64?…"`) |
| `archive` without `fixelf`/`organize` | `options = ["no_fixelf", "no_organize"]` |
| anything else | hooks, or `script` with no engine |

## Build Variables

Available to `build.toml` expansion and hooks:

| Variable | Description |
|----------|-------------|
| `$P` | Package name with version (e.g., `zlib-1.2.13`) |
| `$PN` | Package name (e.g., `zlib`) |
| `$PV` | Package version (e.g., `1.2.13`) |
| `$PVRF` | Version with OS and arch (e.g., `1.2.13.linux.amd64`) |
| `$PKG` | `category.name` (e.g., `sys-libs.zlib`) |
| `$CATEGORY` | Package category (e.g., `sys-libs`) |
| `$WORKDIR` | Working directory for extracted sources |
| `$S` | Source directory (auto-detected or set via env) |
| `$D` | Destination directory (DESTDIR) |
| `$T` | Temporary build directory |
| `$FILESDIR` | The package's `files/` directory |
| `$CHOST` | Target host triplet (e.g., `x86_64-pc-linux-gnu`) |
| `$ARCH` | Canonical target name or the name declared in the port file |
| `$OS` | `linux` |
| `$BITS` | `64` or `32` |
| `$LIBSUFFIX`, `$LIB_SUFFIX` | Library suffix (`64` for amd64, empty otherwise) |
| `$NPROC` | Guest CPUs |
| `$CPPFLAGS` | `-pipe -Wall` to start with, as scripts have it |
| `$SOURCE_DATE_EPOCH` | Explicit `--source-date-epoch`, otherwise the last commit time of the selected TOML, YAML or script file, falling back to its modification time |

Imports are done by the scripts' `importpkg`: they add to `CPPFLAGS`,
`LDFLAGS`, `CPATH`, `C_INCLUDE_PATH`, `LIBRARY_PATH`, `RUSTFLAGS`,
`PKG_CONFIG_PATH`, `CMAKE_PREFIX_PATH`, `CMAKE_SYSTEM_INCLUDE_PATH` and
`CMAKE_SYSTEM_LIBRARY_PATH`. `CMAKE_POLICY_VERSION_MINIMUM=3.5` is set, as
`common/init.sh` does, for CMake 4.

## Output Structure

A successful build normally exports at least one matching SquashFS file.
Before replacing any output, the builder stages all the files and checks
each archive's superblock, length and root directory. Script outputs must
match the selected platform or use `any`. Exports to the same directory
are serialized. If a rename fails, the builder rolls back earlier replacements
and reports any recovery errors. Readers may see individual replacements
during publication. Local daemon publication starts after the set is exported.
Use `--allow-empty` for an intentional no-output job. This exception applies
only to an empty output area. It cannot bypass declared outputs, strict mode
or `archive_load`.
Only `category.name.` outputs are selected. The organizer splits common
files and leaves links from their original locations where appropriate.

| Subpackage | Contents |
|------------|----------|
| `.core` | Executables, runtime files, configuration |
| `.libs` | Shared libraries |
| `.dev` | Headers, static libraries, pkg-config, cmake files |
| `.doc` | Core `man`, `info` and `doc` directories, including those under `share/` |
| `.fonts` | Core `share/fonts` and fonts installed through the font-util tree, except for font-util itself |
| `.mod` | Version-specific Python and Perl modules |

Use `outputs` in a `[[build]]` rule to check the complete set. For example,
a library shipping runtime files, headers and optional documentation could
declare the following when it ships documentation only on amd64.

```toml
outputs = ["core", "libs", "dev", "ARCH:amd64?doc"]
```

When present and nonempty after filtering, the list must match the produced
subpackage IDs. A single `mod` covers the Python or Perl runtime variants.
For example, `demo.tool.mod.1.py3.12.8.linux.amd64.squashfs` and
`demo.tool.mod.1.py3.13.1.linux.amd64.squashfs` both satisfy `mod`.
The Perl helper can also produce runtime-specific `doc` packages.
Without a declaration, normal builds discover the set. Strict mode requires
a nonempty list, rejects unrelated staged entries, and checks the selected
version, operating system and architecture. Files left outside `$D/pkg/main`
after organization cause a warning, or an error in strict mode or for a job
permitted to be empty. The diagnostic lists up to 16 paths and indicates
when more files were found. With `archive_load` and a `post_load` hook, the builder
mounts the first set of compressed packages read-only and refreshes package
aliases before running the hook. Inspect them under `/pkg/main`. Write any
changes to `$D/pkg/main`, which is archived again after the hook. The temporary
compressed copies are removed with the guest state. Without a `post_load`
hook the builder only archives once.

### Inspecting packages

Run `archive` on a package or directory without a checkout, guest, or
external SquashFS tools. Directory inputs select `*.squashfs` files in
filename order, without descending into subdirectories.

```bash
apkg-build archive /tmp/apkg
apkg-build archive --list /tmp/apkg/sys-libs.zlib.libs.1.4.linux.amd64.squashfs
apkg-build archive --verify --list --json -j4 ./bootstrap-out/stage3 >inventory.json
```

The summary checks the header and root and reports the archive SHA-256,
size and compression. `--list` adds the sorted paths and symlink targets.
`--verify` reads every regular file and checks its length, reading hard
links once. Combine both options for per-file SHA-256 digests and an
`xattrs` map of extended attribute names to SHA-256 digests where present. Compare
the archive digest with a trusted reference to detect changes that leave
the package readable. Use `-j` to read up to 16 packages at once (default
one). Reports stay in input order, sorted by filename within directories.

`--json` emits an array. Each entry in a package's optional `entries` list
includes an inode, numeric permission bits, uid, gid and modification time
in Unix seconds. Use `archive::inspect(path, list, verify)` in Rust or
`archive::inspect_many(paths, list, verify, jobs)` to get a result for each
file even if some fail.

### Comparing rebuilds

Use `compare` to see what changed between two SquashFS files or two
directories. Directory comparisons pair files with the same name and
report added and removed packages. A direct file comparison works even
when the two filenames differ.

```bash
apkg-build compare old.squashfs new.squashfs
apkg-build compare --ignore-mtime -j4 --json ./base/stage2 ./base/stage3 >changes.json
```

The command verifies each archive and compares paths, file contents,
types, modes, owners, groups, link targets, hard links, extended attributes
and modification times. `--ignore-mtime` skips the last check. Packing
order, inode numbering and compression can change without affecting tree
equivalence. Device nodes are unsupported because their device numbers
are unavailable to the reader.

The exit status is 0 for equivalent trees, 3 for differences, 1 for
read or comparison errors and 2 for invalid arguments. JSON reports
`byte_identical` for matching archive hashes and `equivalent` for matching
trees. Use `--require-identical` for reproducibility checks that must also
fail on differences in compression, layout or padding. It changes the exit
status while keeping both fields in the report.

Each pair has `before` and `after` archive summaries (`null` for a
missing package) and a list of changed paths and fields. For example,
`{"path":"/bin/tool","fields":["mode","content"]}` identifies a file whose
permissions and contents changed. The library function is
`archive::compare(before, after, ignore_mtime, jobs)`.

### Comparing builds from different checkouts

Recipe files copied outside Git can have different modification times.
Use a fixed timestamp when building generated recipes or comparing two
checkouts. Pass the same value to both builds, for example

```bash
apkg-build build --source-date-epoch 1767225600 --out-dir ./first sys-libs/zlib
apkg-build build --source-date-epoch 1767225600 --out-dir ./second sys-libs/zlib
apkg-build compare --require-identical ./first ./second
```

The option accepts Unix seconds from 0 through 4294967295, the SquashFS
timestamp range. It also applies to recipe selection and source expansion
in `check`, `fetch` and `plan`. In Rust use `Settings::source_date_epoch`.
Recipes and their tools can set their own timestamps. A fixed initial value
alone cannot guarantee identical output. The staged builder uses its
manifest's `epoch`.

### Comparing saved inventories

Keep a verified inventory when you need to compare future builds after
removing the original packages. Include all three archive options.

```bash
apkg-build archive --list --verify --json -j4 ./old >old.json
apkg-build compare --before-json old.json ./new
apkg-build archive --list --verify --json -j4 ./new >new.json
apkg-build compare --before-json --after-json old.json new.json --json >changes.json
```

`--before-json` and `--after-json` select input formats independently.
`--json` selects the output format. With an inventory, packages are always
matched by filename, including single packages. Each filename must be unique
on its side. Paths in JSON are never opened. Use trusted inventories, which
describe the bytes at inspection time. The command checks that the required
fields and digests are present but cannot recheck the original files.
Incomplete listings and summary-only reports fail. The Rust API accepts the
same data as `Vec<archive::Report>` in `archive::compare_reports`.

## Architectures

Use `apkg-build targets` to list built-in architectures, aliases, compiler
options, loaders and distribution platforms. Select an alias with
`targets --arch armhf` or inspect a port with `targets --port local.toml`.
Add `--json` for an array of the same target records returned by
`Settings::target_info()`. This works without a checkout or guest.

| `--arch` | Accepted aliases | AzusaOS | Bootstrap |
|---|---|---|---|
| `amd64` | `x86_64` | Yes | Yes |
| `arm64` | `aarch64` | Yes | Yes |
| `386` | `x86`, `i386`, `i686` | Yes | Debian multilib or unsigned i386 |
| `arm` | `armhf`, `armv7`, `armv7l`, `armv8l` | No | ARMv7 hard float |
| `armv6` | `armv6l` | No | ARMv6 soft float |

The CLI uses the host architecture when recognized and defaults to amd64
otherwise. Cross-architecture emulation can be slow. A 32-bit ARM host
defaults to `arm`. For package builds without an Azusa package tree, use
`--bootstrap` or `--unsigned-root`. The standalone `bootstrap` command
can target every row and [new ports](bootstrap/README.md#defining-a-new-port).

Scripts, imports, Git fetches, helper engines and hooks can all source
`common/init.sh`. For 32-bit ARM, the guest overlay adds the missing
architecture and compiler triplet cases to recognized older versions
of `common/arch.sh`. Custom helpers must support the target themselves.
The checkout on the host stays unchanged.

### 386

nixvm runs i386 programs on its x86-64 guest under `setarch i686`. Azusa
and unsigned roots use `linux.386` packages. A Debian seed uses an amd64
tool layer with multilib GCC. The builder selects 32-bit compiler, assembler
and linker modes for stage 1. Later generations use their own i386 tools.

## Testing

```bash
cargo fmt --all --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --lib --no-default-features -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps
```

The end-to-end tests start with a Debian amd64 guest. Warm its tools once online
and then run the fixtures offline. They use temporary recipes, disks and
output directories and check the actual SquashFS contents.

```bash
cargo run --locked -- bootstrap --arch amd64 --prepare-only
cargo test --locked --offline --test guest -- --ignored --test-threads=1
```

GitHub Actions runs the [guest suite](.github/workflows/guest.yml) weekly,
rebuilds zlib in [three stages](bootstrap/README.md#short-integration-test)
and checks the frozen manifest against the recipes repository.
Use **Debian guest tests → Run workflow** to run it manually. Select
`arm`, `armv6`, `arm64` or `386` in `extra_target` to also install a fresh
Debian toolchain, compare the cached seed reports and prefetch the pinned
zlib source. The job rebuilds zlib offline and links and runs a C program
against the resulting static library. It checks the target's pointer size,
ELF class and dynamic loader. Emulated ARM setup can take well over an hour.
The ordinary CI jobs cover unit tests, CLI tests, documentation, Rust 1.95
and all four static binary targets.

The optional Azusa test builds and imports six on Python 3.11.8 and
3.12.8 and Algorithm::Diff on Perl 5.34.0 and 5.40.0. It uses the
checkout's unchanged helpers in a temporary directory and the indexed
amd64 packages, including pip, wheel and ExtUtils::MakeMaker. Run it
as a regular user with the same cache for both commands. The optional
`azusa_runtimes` checkbox in the manual guest workflow runs both checks
on a fresh runner and requires byte-identical packages. Set
`APKG_TEST_INVENTORY` to a different output file for each local test to
save both inventories. With a binary release, set `APKG_BUILD="$PWD/apkg-build"`
in the environment and skip the Cargo build.

```bash
cargo build --release --locked
export APKG_RECIPES="$PWD/../apkg-recipes"
bash tests/azusa-runtimes.sh
bash tests/azusa-runtimes.sh --offline
```

## License

See the [MIT license](LICENSE).
