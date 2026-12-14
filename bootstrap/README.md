# Standalone amd64 bootstrap

The goal is a set of unsigned build packages that can rebuild itself. The
default [manifest](base.toml) and [shell helpers](init.sh) are embedded in
the binary. A build needs neither Git nor an Azusa package database.

**Verification status** — The stage runner and three passes of zlib have
been tested offline on amd64 KVM. The complete GCC and glibc profile is
experimental. A successful short test does not establish that every base
recipe can rebuild itself.

## Starting a run

Use the release build for long runs. On Linux with access to `/dev/kvm`,
look for `Guest CPU backend: kvm` in the log. The default architecture for
this command is amd64. Every recipe runs in a clean nixvm guest.

```bash
cargo build --locked --release
bin=target/release/apkg-build
"$bin" bootstrap --dry-run
"$bin" bootstrap --fetch-only
"$bin" bootstrap --arch amd64 -j8 --out-dir ./run-1 >run-1.log 2>&1
```

The initial build uses the Debian image pinned in [bootstrap.rs](../src/bootstrap.rs).
The first online run pulls the image and installs build tools with the
distribution package manager. The installed tool layer is cached. The
Debian package repository can change, so keep that layer for repeat runs.
`--image` selects another compatible seed. The shipped manifest assumes a
glibc toolchain. A new image must supply equivalent build dependencies.

If you already have a complete unsigned base, skip the distribution entirely.

```bash
"$bin" bootstrap --unsigned-root --unsigned ./run-1/stage3 --out-dir ./run-2 \
    --offline --distfiles ./distfiles -j8
```

The seed must supply the loader, libraries, Bash, env, compilers, headers,
archive tools and other build dependencies. Use trusted images. The builder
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
  APKG_RECIPES="$PWD" "$bin" shell --arch amd64 --bootstrap=debian </dev/null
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
"$bin" bootstrap --through 1 --out-dir ./base -j8
"$bin" bootstrap --resume --through 2 --out-dir ./base -j8
"$bin" bootstrap --resume --out-dir ./base -j8
```

A checkpoint is written after each successful package. Repeat the original
seed options when resuming. The builder checks seed identity, helper and
epoch, completed recipe order, source pins and exported package digests.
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
plus `APKG_STAGE` (1, 2 or 3). Install into `"$D$core"`, `"$D$dev"` and
`"$D$libs"` as appropriate. These paths already name the final versioned
packages. Automatic splitting is disabled. The native builder fixes ELF
interpreters and enforces the declared outputs. If a package needs another
tool or library in later stages, include its recipe in the manifest.
