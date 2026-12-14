# Standalone three-stage bootstrap

The goal is a set of unsigned build packages that can rebuild itself. The
default [manifest](base.toml) and [shell helpers](init.sh) are embedded in
the binary. A build needs neither Git nor an Azusa package database.

**Verification status** — Short three-stage tests have run on all five
built-in targets. Tests rebuilt zlib on amd64 KVM and compiled and ran
32-bit C programs under ARM emulation. The runtime tests use small
preassembled unsigned seeds. The complete 28-package GCC and glibc profile
is experimental and has yet to finish all three passes in testing.

## Choosing a target

`--arch` defaults to the host. The target controls the distribution image,
compiler triplet, kernel headers, library directory, ELF loader and package
suffix. None of these come from an Azusa package database.

| Target | Initial Debian tools | Unsigned package suffix | glibc loader |
|---|---|---|---|
| `arm` | ARMv7 hard float (armhf) | `.linux.arm.squashfs` | `/lib/ld-linux-armhf.so.3` |
| `armv6` | 32-bit ARM soft float (armel) | `.linux.armv6.squashfs` | `/lib/ld-linux.so.3` |
| `arm64` | AArch64 | `.linux.arm64.squashfs` | `/lib/ld-linux-aarch64.so.1` |
| `386` | amd64 with GCC multilib | `.linux.386.squashfs` | `/lib/ld-linux.so.2` |
| `amd64` | x86-64 | `.linux.amd64.squashfs` | `/lib64/ld-linux-x86-64.so.2` |

Both 32-bit ARM targets run under `setarch linux32` on the AArch64 guest.
The 386 target uses `setarch i686` on x86-64. The initial 386 distribution
must provide Debian's `gcc-multilib` and `g++-multilib`. For cross-CPU builds
the builder packages the guest files using Rust's `fstool` library. This
avoids running a multi-threaded compressor under emulation.

## Defining a new port

When a new target can run on an existing guest ABI, give it its own package
name and compiler defaults in a TOML file. For example, save the following
as `armv7-local.toml` for a hard-float ARMv7 target with NEON.

```toml
name = "armv7-local"
abi = "arm"
chost = "armv7a-local-linux-gnueabihf"
gcc_options = ["--with-arch=armv7-a", "--with-fpu=neon", "--with-float=hard"]
```

```bash
apkg-build bootstrap --port armv7-local.toml --dry-run
apkg-build bootstrap --port armv7-local.toml --out-dir ./local
```

The required `name` becomes `ARCH` and the suffix `.linux.armv7-local.squashfs`.
Choose a new lowercase name containing letters, digits, underscores or
hyphens, starting with a letter or digit. The required `abi` selects a
built-in target's runtime, headers, loader and initial tools. Optional
`chost` and `gcc_options` replace the defaults for that ABI. The latter
accepts GCC configure options of the form `--with-KEY=VALUE` for `arch`,
`cpu`, `tune`, `fpu`, `float` and `abi`. Keep those options compatible with
the selected runtime. They configure the GCC built by the base manifest.

Use the same `--port` file for later builds, shells and resumes. Unsigned
seeds must have the new port's suffix. Scripts that detect the platform
themselves must support the new name. The library equivalent is
`Settings::for_port(Port::parse(text)?)`.

A new instruction set such as RISC-V requires CPU and ELF support in
nixvm first. Register a new execution ABI in [vm.rs](../src/vm.rs) when
that support is available. Stages 2 and 3 must be able to execute the
programs they build.

## Starting a run

Use the release build for long runs. On Linux with access to `/dev/kvm`,
look for `Guest CPU backend: kvm` in the log for amd64 and 386.
Every recipe runs in a clean nixvm guest.

```bash
cargo build --locked --release
bin=target/release/apkg-build
"$bin" bootstrap --arch arm --dry-run
"$bin" bootstrap --arch arm --fetch-only
"$bin" bootstrap --arch arm -j4 --out-dir ./run-1 >run-1.log 2>&1
```

The initial build uses the Debian image pinned in [bootstrap.rs](../src/bootstrap.rs).
The first online run pulls the image and installs build tools with the
distribution package manager. The installed tool layer is cached. The
Debian package repository can change, so keep that layer for repeat runs.
`--image` selects another compatible seed. The shipped manifest assumes a
glibc toolchain. A new image must supply equivalent build dependencies.

Cold ARM tool installation can be slow under emulation
([nixvm issue 39](https://github.com/KarpelesLab/nixvm/issues/39)).
To skip installation entirely, start from an existing unsigned base.
The following command can run offline with the source archives cached
or present in `./distfiles`.

```bash
"$bin" bootstrap --arch arm --unsigned-root --unsigned ./run-1/stage3 --out-dir ./run-2 \
    --offline --distfiles ./distfiles -j8
```

The seed must supply the loader, libraries, Bash, env, compilers, headers,
archive tools and other build dependencies. Include `bin/setarch` for
32-bit roots. Use trusted images. The builder
records their SHA-256 digests for resume and does not authenticate them.
`--unsigned` alone adds packages to the stage 1 distribution. It accepts a
directory or one file and can be repeated. Rebuilt stage 1 outputs replace
corresponding seed packages for the next recipe.

## Inputs and output

* `--fetch-only` downloads or verifies the manifest's source archives.
  It does not start a guest or prepare a distribution. Sources come from
  the pinned upstream URLs. Size and SHA-256 must match before extraction.
  `--distfiles DIR` checks a read-only directory first. A missing file
  falls back to the regular source cache or an online download. A mismatched
  file in the directory stops the run.
* `--offline` requires all source archives locally. With the default seed,
  it also requires a warmed Debian image and tool layer. To warm those
  separately, run the following once from this checkout.

  ```bash
  APKG_RECIPES="$PWD" "$bin" shell --arch arm --bootstrap=debian </dev/null
  ```

* Each of `stage1/`, `stage2/` and `stage3/` contains a separate generation.
  The builder mounts packages under `/pkg/main`, provides version aliases
  and links the tools, headers and libraries into the guest filesystem.
  Every recipe in stages 2 and 3 sees the same preceding generation. A
  partially built generation is never used for those stages.
* `-j` sets guest CPUs, `--mem` the memory ceiling in GiB and `--disk-size`
  the sparse disk limit in GiB per guest. Use `--build-dir` to select scratch
  storage. The default disk limit is 128 GiB. GCC needs substantial scratch
  space and CPU time. `--keep` retains every guest disk, including probes.
* The workspace also contains generated recipes in `.recipes/` and a
  checkpoint in `bootstrap.json`. Only one writer may use a workspace.
  A fresh run requires an empty directory. Use a new one to start over.

## Stopping and continuing

```bash
"$bin" bootstrap --arch arm --through 1 --out-dir ./base -j8
"$bin" bootstrap --arch arm --resume --through 2 --out-dir ./base -j8
"$bin" bootstrap --arch arm --resume --out-dir ./base -j8
```

A checkpoint is written after each successful package. Repeat the original
target and seed options when resuming. The builder checks the package
architecture, ABI, compiler options, seed identity, helper and epoch,
completed recipe order, source pins and exported package digests.
Use a fresh workspace for checkpoints from the earlier amd64-only runner.
A change to a completed recipe requires a new workspace. You can correct a
pending recipe in a custom manifest and retry. A failed package starts
again from its sources. Unlisted SquashFS files in a completed stage are
rejected. Keep the workspace private to the run.

The default verification runs in the new generation alone, including when
stopping early. It checks tools, compiles and executes a C program linked
with zlib and a C++ program, and exercises patchelf and mksquashfs.
Checkpoints identify the inputs used and the files actually produced. There
is no requirement for byte-identical archives across generations.

## Short integration test

Run this from the project root. The fixture copies a small compiler runtime
from the Debian amd64 seed and rebuilds zlib from source in all three
generations. It compiles a test program against the exact static zlib archive
in each generation. Its synthetic glibc packages are for testing only.
It needs a Debian compiler that runs on the target ABI. The 386 multilib
seed has a 64-bit compiler, so this fixture cannot copy it into a 386 root.

```bash
"$bin" bootstrap --manifest tests/fixtures/bootstrap-smoke.toml \
    --arch amd64 -j6 --disk-size 4 --out-dir ./smoke
"$bin" bootstrap --manifest tests/fixtures/bootstrap-smoke.toml \
    --arch amd64 -j6 --disk-size 4 --out-dir ./smoke-again \
    --offline --unsigned-root --unsigned ./smoke/stage3
```

## Custom package lists

Pass `--manifest FILE` to replace the embedded list. Start with a copy of
[base.toml](base.toml). Supply an integer `epoch` for `SOURCE_DATE_EPOCH`,
an optional Bash `verify` script and one or more ordered `[[package]]` entries.
Each entry has `name` in category/name form, `version`, a nonempty
`outputs` array and a Bash `script`. Supply `source`, `size` and `sha256`
together for one literal HTTPS archive. Use `URL -> filename` for a rename.
Omit all three for a recipe that works entirely from the mounted packages.

The script starts in the extracted source directory or an empty work
directory. It receives the [normal build variables](../README.md#build-variables)
plus `APKG_STAGE` (1, 2 or 3), `BOOTSTRAP_ABI`, `BOOTSTRAP_GCC_OPTIONS`,
`KERNEL_ARCH` and `GLIBC_LOADER`. The `verify` script receives the same target
settings, including `ARCH`, `BITS`, `LIBSUFFIX` and `CHOST`. The build helper
sets `libdir` to `lib$LIBSUFFIX`. Install into `"$D$core"`, `"$D$dev"` and
`"$D$libs"` as appropriate. These paths already name the final versioned
packages. Automatic splitting is disabled. The native builder fixes ELF
interpreters and enforces the declared outputs. If a package needs another
tool or library in later stages, include its recipe in the manifest.
