# apkg-build

A package build system for [Azusa OS](https://github.com/AzusaOS). It builds
software from the [azusa-opensource-recipes](https://github.com/AzusaOS/azusa-opensource-recipes)
repository into SquashFS packages for the Azusa package manager.

Builds run in an AzusaOS userland provided by [nixvm](https://crates.io/crates/nixvm):
a VM-style sandbox that runs real Linux binaries by emulating Linux syscalls
(KVM-accelerated on x86-64 Linux, a software CPU elsewhere). There is no QEMU,
no guest kernel, no root, and no prebuilt image: the root is assembled from
signed Azusa packages, fetched on demand.

## Features

- **Two recipe kinds**: `.sh` build scripts, run as they are, and declarative
  `build.toml` recipes
- **Build engines** for `build.toml`: autoconf, CMake, Meson, or custom hooks,
  detected automatically when not given
- **Sandboxed**: every command runs in nixvm, against the signed package tree
  at `/pkg/main`; the host is only touched through the build, output and
  cache directories
- **Cross-architecture**: amd64, arm64 and 386 guests (`--arch`)
- **Reproducible builds**: `SOURCE_DATE_EPOCH` from the recipe's last commit,
  deterministic archives, root-owned packages
- **Checked downloads**: sizes and SHA-1/SHA-256/SHA3-256 kept in
  `metadata.toml`; sources come from the Azusa source cache first
- **Automatic organization** into core, libs, dev, doc, fonts and module
  sub-packages

## Installation

Each [release](https://github.com/AzusaOS/apkg-build/releases) carries static,
libc-free binaries for x86-64, aarch64, i686 and armv7 Linux (built with
[fullrust](https://github.com/KarpelesLab/fullrust)): they need nothing but a
Linux kernel.

```bash
v=v0.1.0  # the release to install
curl -L "https://github.com/AzusaOS/apkg-build/releases/download/$v/apkg-build-$v-linux-x86_64.tar.gz" | tar xz
./apkg-build --version
```

Or from source, with Rust 1.95 or newer:

```bash
cargo install apkg-build
# or, from a checkout: cargo install --path .
```

Build in release mode for real use: the whole syscall layer is in-process, and
an unoptimized build is several times slower.

### As a library

The crate is also a library: the command line is its `cli` feature (on by
default, the only user of clap).

```toml
apkg-build = { version = "0.1", default-features = false }
```

```rust
use apkg_build::{Settings, build_package, repo};

let recipes = repo::ensure()?;
let mut settings = Settings::new("amd64");
settings.jobs = Some(8);
let packages = build_package(&recipes, "sys-libs/zlib", &settings)?;
```

See [docs.rs](https://docs.rs/apkg-build) for the modules (recipes, the
sandbox, conversion, Repology).

## Releases

[release-plz](https://release-plz.dev) keeps a release PR open on `master`
with the next version and its changelog; merging it publishes the crate to
crates.io, tags the release and attaches the binaries
(`.github/workflows/release-binaries.yml`).

## Usage

```bash
apkg-build update                         # git pull the recipes repository
apkg-build build zlib                     # by name...
apkg-build build sys-libs/zlib            # ...or category/name
apkg-build build -V 1.2.13 sys-libs/zlib  # a specific version
apkg-build build --arch arm64 sys-libs/zlib
apkg-build build --script sys-libs/zlib   # use the .sh even if there's a build.toml
apkg-build shell sys-libs/zlib            # interactive shell in the build sandbox
apkg-build outdated sys-libs/ jq          # compare with upstream (Repology)
apkg-build convert sys-apps/sed           # draft a build.toml from the .sh scripts
apkg-build migrate                        # build.yaml/metadata.yaml -> TOML, every package
```

Build options:

| Option | Description |
|--------|-------------|
| `-V`, `--pkg-version` | Version to build (default: the latest) |
| `--arch` | `amd64`, `arm64` or `386` (default: the host's) |
| `--script` | Build from the `.sh` script even when there is a `build.toml` |
| `--keep` | Keep the build directory afterwards (it is always kept on failure) |
| `--offline` | Use only cached packages and downloads |
| `-j`, `--jobs` | Guest CPUs (default: all) |
| `--mem` | Guest memory ceiling in GiB |
| `--debug` | Scripts: open a shell in the sandbox when the build fails (`DEBUG=1`) |
| `--out-dir` | Where packages go (`$APKG_OUT`, default `/tmp/apkg`) |
| `--build-dir` | Host directory used as `/build` (`$APKG_BUILD_DIR`, default `/build` if writable, else `~/.cache/apkg-build/build`) |
| `--unsigned PATH` | An unsigned package (`<name>.<os>.<arch>.squashfs`) or a directory of them, served in `/pkg/main` over the repository's, to build against packages not released yet; repeatable |

Running as root also copies packages to `/var/lib/apkg/unsigned/`, for a local
apkg daemon to load.

## Recipe Repository

The repository is used from `$APKG_RECIPES`, `~/apkg-recipes` or
`~/projects/apkg-recipes`, and otherwise cloned to `~/.cache/apkg-recipes`.

Each package is a directory:

```
category/package-name/
├── build.toml       # declarative recipe, or...
├── name-1.2.3.sh    # ...build scripts, one per version
├── metadata.toml    # download sizes & hashes (maintained by builds)
├── azusa.yaml       # optional package metadata
└── files/           # patches and other files
```

When a package has both, `build.toml` is used unless `--script` is given.

## The Build Sandbox

Each build gets a fresh nixvm sandbox:

| Guest path | What it is |
|------------|------------|
| `/` | A writable root, initialized by Azusa's `makeroot.sh` (kept under `~/.cache/apkg-build/vm` during the build) |
| `/pkg/main` | The signed Azusa package tree (cached in `~/.nixvm/apkg`), under a writable overlay; on an AzusaOS host, the host's own `/pkg/main` for its architecture (`NIXVM_HOST_PKG=0` to use the index instead) |
| `/build` | The host build directory |
| `/tmp/apkg` | The host output directory |
| `/root/azusa-opensource-recipes` | The recipes repository (changes made there are discarded) |

Host files show as owned by root in the guest, so packages never carry the
invoking user's uid. The guest has network access; `/build/bin` (first in
`PATH`) holds a no-op `ldconfig`, as installs that run one would otherwise
walk every package's libraries.

## build.toml Format

```toml
[versions]
list = ["1.0.0", "1.1.0", "1.2.0"]
stable = "1.2.0"

[[build]]
version = "1.*"                 # glob; the first matching entry is used
source = [
  "https://example.com/pkg-${PV}.tar.gz",
  "https://example.com/extra.zip -> extra.zip",   # save under another name
]
source_script = []              # shell snippets printing more source URLs
patches = ["001-fix-build.patch", "gcc15/fix.patch"]   # paths under files/
engine = "autoconf"             # autoconf, cmake, meson, none, or auto/empty
options = ["autoreconf"]        # see the engines below; also no_organize
arguments = ["--enable-shared", "--disable-static"]
env = [
  "CFLAGS=-O2",
  "S=${WORKDIR}/custom-dir",    # override the source directory
]
import = [
  "sys-libs/zlib:1.2",          # package (optionally a version prefix)
  "libpng",                     # or a pkg-config name
]

# hooks: shell commands, run with bash
configure_pre = []
configure_post = []
compile_pre = []
compile_post = []
install_pre = []
install_post = []

# archive, load the packages into the sandbox's /pkg/main, run post_load,
# and archive again
archive_load = false
post_load = []
```

### Patches

`patches` are paths under the package's `files/` directory (subdirectories
allowed). Each is applied in the source directory with `patch -Nt`, trying
`-p1`, then `-p0`, then `-p2`, as the scripts' `apatch` does; one that
doesn't apply fails the build. A patch that only some versions need goes in a
`[[build]]` entry matching those versions, or behind a conditional
(`"PV:1.2.3?fix.patch"`).

The recipes repository is used as it is on disk, so patches not committed yet
are picked up.

### Conditionals

Any list entry may be prefixed with `VAR:value?`, keeping it only when the
variable has that value:

```toml
arguments = ["ARCH:amd64?--enable-sse2", "ARCH:arm64?--enable-neon"]
```

### Expansion

`source`, `env` values and `arguments` are expanded like shell words:
`$VAR`, `${VAR}`, `${VAR:-default}`, `${VAR:+alt}`, `${VAR%pat}`,
`${VAR%%pat}`, `${VAR#pat}`, `${VAR##pat}`, `${VAR/pat/rep}`,
`${VAR//pat/rep}` and `${#VAR}`.

### Migrating from build.yaml

A package with a `build.yaml` and no `build.toml` is built from the YAML as
it is (read as `migrate` would convert it); new download hashes go to its
`metadata.yaml`, as the Go tool kept them.

`apkg-build migrate [package]` rewrites `build.yaml` and `metadata.yaml` as
`build.toml` and `metadata.toml` (same fields), and checks the result reads
back identically before deleting the YAML. A version written as a bare YAML
number that can't be kept exactly (`1.10`) is refused: quote it first.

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

`apkg-build convert` drafts a `build.toml` from a package's scripts by
recognizing these calls; review the result.

## Build Engines

### autoconf

```
./configure --prefix=... && make && make install
```

Options:
- `autoreconf`: run `libtoolize` and `autoreconf -fi` first
- `light`: only `--prefix`, no other standard configure flags
- `213`: no `--docdir` flag (for older autoconf)
- `build_in_tree`: build in the source directory instead of `$T`

`config.sub`/`config.guess` are replaced with current ones before configuring.

### cmake

```
cmake -G Ninja ... && ninja && ninja install
```

`CMAKE_ROOT` (in `env`) points at the `CMakeLists.txt` directory when it isn't
`$S`.

### meson

```
meson setup ... && ninja && ninja install
```

`MESON_ROOT` (in `env`) points at the `meson.build` directory when it isn't
`$S`.

### none

No build commands; the hooks do everything (in `$S`).

### auto

Picks cmake (`CMakeLists.txt`), meson (`meson.build`, `meson_options.txt`),
autoconf (`configure`), or autoconf with `autoreconf` (`configure.ac`).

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
| `$ARCH` | Target architecture (`amd64`, `arm64`, `386`) |
| `$OS` | `linux` |
| `$BITS` | `64` or `32` |
| `$LIBSUFFIX` | Library suffix (`64` for amd64, empty otherwise) |
| `$SOURCE_DATE_EPOCH` | Time of the recipe's last commit |

Imports add to `CPPFLAGS`, `LDFLAGS`, `CPATH`, `CMAKE_SYSTEM_INCLUDE_PATH` and
`CMAKE_SYSTEM_LIBRARY_PATH`.

## Output Structure

Built packages are organized into subpackages:

| Subpackage | Contents |
|------------|----------|
| `.core` | Executables, runtime files, configuration |
| `.libs` | Shared libraries |
| `.dev` | Headers, static libraries, pkg-config, cmake files |
| `.doc` | Man pages, info files, documentation |
| `.fonts` | Font files |
| `.mod.pyX.Y` | Python version-specific modules |

## Architectures

amd64 and arm64 run on nixvm guests of their own (an arm64 guest on an x86-64
host is emulated, and much slower). 32-bit ARM (`arm`) can't be built: nixvm
0.0.14 runs 32-bit ARM programs, but the recipes' `common/arch.sh` doesn't
know the architecture.

### 386

nixvm has no i386 guest. A 386 build runs on an x86-64 guest whose root
and `/pkg/main` come from the `linux.386` packages: everything runs as i386
programs through nixvm's ia32 compatibility layer. Every command runs under
`setarch i686`, so `uname -m` says `i686`, as `common/arch.sh` and
`config.guess` expect.

## License

MIT: see [LICENSE](LICENSE).
