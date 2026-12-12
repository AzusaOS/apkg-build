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
- **Build engines** for `build.toml`: autoconf, CMake, Meson, make, Python,
  Perl, waf, or custom shell hooks (with the scripts' helpers), detected
  automatically when not given
- **Sandboxed**: every command runs in nixvm, against the signed package tree
  at `/pkg/main`; the host is only touched through the build, output and
  cache directories
- **Cross-architecture**: amd64, arm64 and 386 guests (`--arch`), and 32-bit ARM in bootstrap mode
- **Bootstrap mode**: build on a Debian (or other) root without apkg, for new architectures or when Azusa itself is broken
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
| `--arch` | `amd64`, `arm64`, `386`, or `arm` with `--bootstrap` (default: the host's) |
| `--script` | Build from the `.sh` script even when there is a `build.toml` |
| `--keep` | Keep the build's disk image afterwards, failed or not (its path is printed) |
| `--offline` | Use only cached packages and downloads |
| `-j`, `--jobs` | Guest CPUs (default: all) |
| `--mem` | Guest memory ceiling in GiB |
| `--debug` | Scripts: open a shell in the sandbox when the build fails (`DEBUG=1`) |
| `--out-dir` | Where packages go (`$APKG_OUT`, default `/tmp/apkg`) |
| `--build-dir` | Where the builds' disk images go (`$APKG_BUILD_DIR`, default `~/.cache/apkg-build/build`) |
| `--disk-size GIB` | The most a build can write (default 128): the image is sparse, so it takes only what's written |
| `--bootstrap[=IMAGE]` | Build on a distribution's root instead of AzusaOS's, without apkg (see [Bootstrap Mode](#bootstrap-mode)); `IMAGE` is `debian` (the default), `alpine` or a registry reference |
| `--bootstrap-pkg NAME` | Bootstrap mode: one more of the distribution's packages to install with the build tools; repeatable |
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

Each build gets a fresh nixvm sandbox and its own disk: an ext4 filesystem in
a sparse image file (`<package>-<version>.<arch>.ext4` in the build directory),
made with [fstool](https://crates.io/crates/fstool). Everything the build
writes goes to that disk, never to a host directory; the packages are copied
out of it at the end, and the image is removed (`--keep` keeps it, to mount or
open with fstool).

| Guest path | What it is |
|------------|------------|
| `/` | A writable root, initialized by Azusa's `makeroot.sh`, its changes on the build's disk |
| `/pkg/main` | The signed Azusa package tree (cached in `~/.nixvm/apkg`), under a writable overlay on the build's disk; on an AzusaOS host, the host's own `/pkg/main` for its architecture (`NIXVM_HOST_PKG=0` to use the index instead) |
| `/build` | The build directory, on the build's disk |
| `/tmp/apkg` | Where packages are written, on the build's disk (copied to `--out-dir` after) |
| `/root/azusa-opensource-recipes` | The recipes repository, read from the host (changes made there are discarded) |

On its disk the build is root, as on a real machine: files keep the owners and
modes it gives them, and the host user's permissions don't come into it. The
guest has network access; `/build/bin` (first in `PATH`) holds a no-op
`ldconfig`, as installs that run one would otherwise walk every package's
libraries.

## Bootstrap Mode

`--bootstrap` builds without AzusaOS's package tree: to start a new
architecture, or to rebuild a critical package while apkg or the package is
broken. The build runs on a stock distribution root pulled from a container
registry, Debian 13 by default (glibc, as Azusa is), pinned by digest:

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
  `sys-libs.zlib.libs.linux.amd64`). That's how a package built in bootstrap
  mode feeds the next build: pass the output directory as `--unsigned`.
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

32-bit ARM (`--arch arm`) is only available in bootstrap mode, since there are
no Azusa arm packages yet. It runs the image's `linux/arm/v7` build as 32-bit
programs on an aarch64 guest, under `setarch linux32`. Debian's armhf `apt`
can't verify repository signatures under nixvm yet (KarpelesLab/nixvm#37).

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

Steps, in order: download and extract the sources, apply `patches`, import,
apply `env`, run `prepare`, run the engine (with its hooks), then fixelf,
organize and archive (see `options`).

### Sources

Each `source` entry is downloaded (from the Azusa source cache first),
checked against `metadata.toml` and extracted into `$WORKDIR`; `$S` is the
first directory extracted. Besides URLs:

- `pypi` / `pypi:name`: the source release of the PyPI project (`$PN` by
  default) at `$PV`, as the scripts' `pythondownload` finds it.
- `git+URL#ref`: a checkout of a tag, branch or commit, by the scripts'
  `fetchgit` (with submodules; from the source cache when it has it). Not
  hashed.

```toml
source = ["pypi"]
source = ["git+https://github.com/google/snappy.git#${PV}"]
```

### Hooks

Hooks are shell, run by bash. Each may be a list of snippets or one
(multi-line) string; each snippet runs in its own bash, with:

- the recipes' `common/init.sh` helpers loaded, as in a build script:
  `apatch`, `aautoreconf`, `importpkg`, `dobin`, `dosbin`, `doman`, `dodoc`,
  `makepkgconfig`, `inherit` (then `pythonsetup`, `perlsetup`, `dowaf`, …),
  `ver_cut`, `die`, … and their variables (`$LIB_SUFFIX`, `$NPROC`,
  `$CHPATH`, `$BASEDIR`, `$ROOTDIR`, `$MULTILIB`);
- `set -eo pipefail`: a failing command fails the build;
- the variables it **exports** kept for every later step (hooks and engine
  commands alike): `export CFLAGS="$CFLAGS -fcommon"` in `prepare` is seen by
  configure. Plain assignments and the working directory don't carry over.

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
| `skip_symlinks` | mark the packages as left out of the global symlinks (`skipsymlinks`) |

### Patches

`patches` are paths under the package's `files/` directory (subdirectories
allowed, and globs: `gcc15/*.patch`, applied in version order). Each is
applied in the source directory with `patch -Nt`, trying `-p1`, then `-p0`,
then `-p2`, as the scripts' `apatch` does; one that doesn't apply fails the
build. A patch that only some versions need goes in a `[[build]]` entry
matching those versions, or behind a conditional (`"PV:1.2.3?fix.patch"`).

The recipes repository is used as it is on disk, so patches not committed yet
are picked up.

### Conditionals

Any list entry may be prefixed with `VAR:pattern?`, keeping it only when the
variable matches the pattern, or `VAR!pattern?`, keeping it only when it
doesn't. A pattern is one or more globs separated by `|`:

```toml
arguments = [
  "ARCH:amd64?--enable-sse2",
  "ARCH:arm64?--enable-neon",
  "ARCH!amd64|arm64?--disable-asm",
  "PV:1.*?--with-legacy",
]
```

### Expansion

`source`, `env` values, `arguments`, `compile_args` and `install_args` are
expanded like shell words: `$VAR`, `${VAR}`, `${VAR:-default}`,
`${VAR:+alt}`, `${VAR%pat}`, `${VAR%%pat}`, `${VAR#pat}`, `${VAR##pat}`,
`${VAR/pat/rep}`, `${VAR//pat/rep}` and `${#VAR}`. Hooks are shell: they
expand their own.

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

`apkg-build convert` writes a `build.toml` from a package's scripts. A
script of the usual shape (downloads, patches, imports, exports, one
`doconf`/`docmake`/`domeson`/`perlsetup`/`pythonsetup`/
`python_do_standard_package`/`dowaf` call or a plain `make` and
`make install`, then `finalize`) becomes engine settings, with the commands
around the engine call as `prepare` and `install_post` hooks. Any other
script is kept whole: its leading downloads as `source`, the rest as the
`script` hook of engine `none`, which runs it with the same helpers and
variables. An older version whose script converts differently gets its own
`[[build]]` entry. Review the result. (Of the repository's 1559 packages
with scripts, 1244 convert declaratively.)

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
`install_args` to the install command; a target among `install_args`
replaces `install` (`install_args = ["install-strip"]`). For `python`,
`perl` and `waf`, configure, compile and install are one helper call: the
`_pre` hooks run before it and the `_post` hooks after.

autoconf passes the standard Azusa paths (`--prefix`, `--sysconfdir=/etc`,
`--localstatedir=/var`, `--host`/`--build`, `--includedir`, `--libdir`,
`--datarootdir`, `--mandir`, `--docdir`), as `doconf` does, and replaces
`config.sub`/`config.guess` with current ones first.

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
| `$ARCH` | Target architecture (`amd64`, `arm64`, `386`) |
| `$OS` | `linux` |
| `$BITS` | `64` or `32` |
| `$LIBSUFFIX`, `$LIB_SUFFIX` | Library suffix (`64` for amd64, empty otherwise) |
| `$NPROC` | Guest CPUs |
| `$CPPFLAGS` | `-pipe -Wall` to start with, as scripts have it |
| `$SOURCE_DATE_EPOCH` | Time of the recipe's last commit |

Imports are done by the scripts' `importpkg`: they add to `CPPFLAGS`,
`LDFLAGS`, `CPATH`, `C_INCLUDE_PATH`, `LIBRARY_PATH`, `RUSTFLAGS`,
`PKG_CONFIG_PATH`, `CMAKE_PREFIX_PATH`, `CMAKE_SYSTEM_INCLUDE_PATH` and
`CMAKE_SYSTEM_LIBRARY_PATH`. `CMAKE_POLICY_VERSION_MINIMUM=3.5` is set, as
`common/init.sh` does, for CMake 4.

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
host is emulated, and much slower). 32-bit ARM (`arm`) has no Azusa packages
yet: it builds in [bootstrap mode](#bootstrap-mode) only. The recipes'
`common/arch.sh` doesn't know the architecture either, so `.sh` recipes don't
build for it yet.

### 386

nixvm has no i386 guest. A 386 build runs on an x86-64 guest whose root
and `/pkg/main` come from the `linux.386` packages: everything runs as i386
programs through nixvm's ia32 compatibility layer. Every command runs under
`setarch i686`, so `uname -m` says `i686`, as `common/arch.sh` and
`config.guess` expect.

## License

MIT: see [LICENSE](LICENSE).
