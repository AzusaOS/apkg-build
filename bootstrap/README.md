# Standalone three-stage bootstrap

The goal is a set of unsigned build packages that can rebuild itself. The
default [manifest](base.toml) and [shell helpers](init.sh) are embedded in
the binary. A build needs neither Git nor an Azusa package database.

**Verification status** — All 90 jobs completed offline on amd64 KVM
with the [manifest at 0f46298](https://github.com/AzusaOS/apkg-build/blob/0f462989ceb44e0368920fdc178dfad9c15eaa94/bootstrap/base.toml).
The first stage used a cached Debian toolchain. The next two stages used
only the preceding unsigned packages, with four concurrent package jobs.
All three guest checks passed, including C and C++ compilation, Python
and Perl imports and SquashFS creation. All 102 archives passed checkpoint
verification and a full read of their contents.

| Stage | Package builds | Archives | Entries |
| --- | ---: | ---: | ---: |
| 1 | 30 | 34 | 10,910 |
| 2 | 30 | 34 | 10,843 |
| 3 | 30 | 34 | 10,843 |

Stages 2 and 3 had the same paths and permissions. Nine archives matched
byte for byte. In the other 25, file contents changed at 351 paths. For
example, the stage 2 `find` executable still recorded Debian GCC 14 from
the stage 1 glibc startup objects. Stage 3 recorded only GCC 15.2.
The executable code in `find` matched across those stages.

A [further rebuild from stage 3](#rebuilding-from-a-fixed-seed) on amd64
reproduced **all 34 archives byte for byte**. This included GCC 15.2,
glibc 2.41, binutils 2.45 and both language runtimes. The new generation
passed the same guest checks. These results apply to this manifest,
target and seed.

Short three-stage tests have run on all five built-in targets with small
seeds. Separate tests built zlib and ran both static and shared zlib clients
on each target. The full ARMv7 toolchain remains unverified. The manual
guest workflow can repeat the cold Debian install, static link and ELF
loader checks for ARMv6, ARMv7, ARM64 and 386 with `extra_target`.

The minimal seed has fewer optional build tools than Debian. In the
amd64 comparison the unsigned rebuild lacked 39 glibc message catalogs,
27 GCC and glibc Info paths and Python's optional `_crypt` extension.
The seed lacks `msgfmt`, `makeinfo` and libxcrypt development files.
Select the [extended toolchain](#extended-toolchain) if your later stages
require those outputs. Adding Debian packages with `--bootstrap-pkg` only
affects stage 1.

## Exporting the manifest or individual recipes

Use `bootstrap export` to save the manifest embedded in an installed binary.
This preserves its pins and scripts without a recipes checkout, network access
or a guest. With `--manifest FILE` the input comes from that file instead.

```bash
apkg-build bootstrap export -o pinned.toml
apkg-build bootstrap export sys-libs/zlib -o zlib.toml
apkg-build bootstrap --manifest zlib.toml --arch amd64 --fetch-only
apkg-build bootstrap --manifest zlib.toml --arch amd64 --through 1 --out-dir ./zlib-test
```

The default is to print the whole validated file to stdout. `-o` writes
atomically. To select a subset, give exact `category/name` arguments.
The builder preserves manifest order, extra sources and output names.
It rejects unknown or repeated packages. A partial selection clears
`verify` because the script expects a complete toolchain. The builder
still checks pins, output names and archive hashes. Use `--through 1`
with a suitable distribution or unsigned seed to supply dependencies.
There is no automatic dependency selection. For example, to repeat just
the compiler build with an existing complete toolchain and cached sources,
run the following from a directory containing `base/stage1`.

```bash
apkg-build bootstrap export sys-devel/gcc -o gcc.toml
apkg-build bootstrap --manifest gcc.toml --arch amd64 --through 1 --offline \
    --unsigned-root --unsigned ./base/stage1 --out-dir ./gcc-test -j8
```

Each subset needs its own workspace. Keep the original manifest for
resumes. The Rust API is `stages::Manifest::export(text, names)`.

## Extended toolchain

Use `bootstrap export --extended` to generate a standalone manifest with
33 packages, 42 source files and 99 jobs. It adds libxcrypt, Texinfo
and gettext after Perl, before Python. Python uses the matching libxcrypt
headers and library. Stage 2 and stage 3 use the preceding generation's
`makeinfo` and `msgfmt` to build manuals and translations.

```bash
apkg-build bootstrap export --extended -o extended.toml
apkg-build bootstrap --manifest extended.toml --dry-run --json
apkg-build bootstrap --manifest extended.toml --fetch-only -j4
apkg-build bootstrap --manifest extended.toml --offline --out-dir ./extended \
    --arch amd64 --unsigned-root --unsigned ./base/stage3 --package-jobs 2 -j4
```

The last command assumes an existing unsigned amd64 toolchain. For
a fresh Debian build omit `--offline`, `--unsigned-root` and `--unsigned
./base/stage3`. Use the exported file for all commands on this workspace,
including `--status` and `--resume`. The shorter default remains unchanged.

The extended guest check imports `_crypt`, compiles a message catalog and
generates an Info document. From stage 2 it also checks the glibc manual,
a glibc message catalog and all six GCC manuals and their menu entries.
GCC installs several manuals in parallel. With Texinfo in the seed, its
recipe rebuilds the menu once after installation to avoid losing entries.

You can select a subset with
`bootstrap export --extended sys-libs/zlib sys-libs/libxcrypt dev-lang/python`.
This builds both required libraries before Python. A Python-only subset needs
their headers and libraries in the seed. The build checks both imports
before installing Python.

An amd64 KVM run from an unsigned seed completed all 99 jobs offline
with the [profile at bb1263f](https://github.com/AzusaOS/apkg-build/tree/bb1263f95c7a489c27ce1593995715338fda55f2/bootstrap).
All 111 archives verified. Both later generations contained all 67 paths
missing from the minimal rebuild. Of the 37 stage 2 and stage 3 archive
pairs, 36 were byte-identical. The only difference was GCC's incomplete
`share/info/dir` menu.

After the menu fix, GCC was rebuilt separately against each preceding
generation. Both compiler packages were byte-identical. With those
packages in place, both sets passed the stronger guest checks and all 37
pairs matched byte for byte. The full 99-job run predates the fix.
Keep older exported manifests for existing workspaces. Export a fresh
extended manifest for new builds to include the corrected GCC recipe.

The Rust API is `stages::Manifest::extended()`. This profile uses
[extra package definitions](extra-packages.toml) embedded alongside the
base manifest. That fragment supplies the GCC menu step, a Python build
script and additional guest checks. Use the exported TOML as `--manifest`. The extra packages
currently have shell recipes upstream, so `bootstrap freeze` cannot
refresh the extended file. Refresh the base pins as usual and check
the extra source sizes and SHA-256 digests separately when updating them.

## Refreshing from apkg-recipes

The embedded [base.toml](base.toml) freezes 30 packages and 39 source files
from [the recipes checkout](https://github.com/AzusaOS/azusa-opensource-recipes/tree/42100390a4e6281b9cbeffbea17608ae5134d5ad).
This includes the nine patches for Bash. Updating that checkout alone leaves
existing binaries and runs unchanged.

To use a different checkout immediately, generate a separate file and pass
it to the builder. Run these commands from the `apkg-build` project root.

```bash
cargo build --locked --release
bin=target/release/apkg-build
"$bin" bootstrap freeze --recipes ../apkg-recipes --output ./local.toml
"$bin" bootstrap --manifest ./local.toml --arch arm --dry-run
"$bin" bootstrap --manifest ./local.toml --arch arm --fetch-only
```

Without `--recipes`, the generator uses `APKG_RECIPES` or the normal
checkout search. It reads local files only. It never pulls Git changes,
downloads sources or executes recipe scripts. Without `--manifest`, the
template is the binary's embedded manifest. Without `--output`, the
generated TOML goes to stdout. Use `--check` to compare the template with
the regenerated TOML and exit with an error if they differ.

To update the embedded default, edit the package order, outputs, build
scripts or verification in `bootstrap/base.toml` as needed. For a new entry,
start with just `name`, `outputs` and `script`. Then refresh and review the
snapshot before committing it.

```bash
export APKG_RECIPES="$PWD/../apkg-recipes"
"$bin" bootstrap freeze --manifest bootstrap/base.toml --output bootstrap/base.toml
git diff -- bootstrap/base.toml
"$bin" bootstrap freeze --manifest bootstrap/base.toml --check
cargo build --locked --release
"$bin" bootstrap freeze --check
```

For each package the generator selects `versions.stable` when set, otherwise
the greatest version in `versions.list`. It uses the first matching build
rule in `build.toml` and takes the byte count and SHA-256 from `metadata.toml`
by local filename. A rename such as `URL -> filename` is preserved. Source
URLs can use package variables such as `$P`, `$PN` and `$PV`, including
literal version slices. For example, `${PV:0:4}` selects `2019` from
`20190410`. Each recipe needs a static HTTPS source list.
Architecture-dependent URLs, shell-only
recipes and dynamic `source_script` entries cannot be frozen.

The generator validates the entire result before replacing a file atomically.
It rewrites TOML formatting and comments outside scripts. Keep explanatory
comments inside the scripts or in this guide. Review changes to patches and
build requirements when updating versions. The generator preserves the
bootstrap scripts and ignores the regular recipe's build hooks.
If zlib changes, copy its updated package entry into the
[smoke fixture](../tests/fixtures/bootstrap-smoke.toml). The unit tests
check that the smoke build uses the same recipe as the full profile.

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
"$bin" bootstrap export -o run-1.toml
"$bin" bootstrap --manifest run-1.toml --arch arm --dry-run
"$bin" bootstrap --manifest run-1.toml --arch arm --fetch-only
"$bin" bootstrap --manifest run-1.toml --arch arm -j4 --out-dir ./run-1 >run-1.log 2>&1
```

Save the manifest beside the workspace so the new directory starts empty.
Use that file and keep the same binary for resumes. A new release can
change the default scripts, helper or source pins.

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

`bootstrap --dry-run --json` reports the target, stage roots, output paths,
whether each stage runs offline, and the common package order with source
pins and expected outputs. `total_jobs` counts package builds through the
selected stage. `source_bytes` sums the source sizes once across the list,
including repeated sources. `unique_sources` and `unique_source_bytes` count
each distinct combination of URL, filename, size and SHA-256 once. These
totals do not inspect local caches or contact the registry. The library API is `stages::Manifest::preview`.

```bash
"$bin" targets --arch armhf --json
"$bin" bootstrap --arch arm --through 2 --dry-run --json >plan.json
```

* `--fetch-only` downloads or verifies the manifest's source archives.
  It does not start a guest or prepare a distribution. Sources come from
  the pinned upstream URLs. Size and SHA-256 must match before extraction.
  `--distfiles DIR` checks a read-only directory first. A missing file
  falls back to the regular source cache or an online download. A mismatched
  file in the directory stops the run. Set `--fetch-only -j4` to download
  or verify up to four archives concurrently. The default is one transfer
  at a time, capped at 16 with `-j`. Offline verification reports every
  missing or invalid source in manifest order. A pin shared by several
  packages requires just one download or check. Each package still receives
  its result or error in manifest order. Matching exports made from the
  same file are also copied and verified once.
* Use `--export-dir` with `--fetch-only` to collect all pinned sources
  under their archive names. Keep the same manifest when transferring
  them. To verify the directory in isolation, use an empty cache.

  ```bash
  "$bin" bootstrap --fetch-only --export-dir ./distfiles --json >sources.json
  cache=$(mktemp -d)
  XDG_CACHE_HOME="$cache" "$bin" bootstrap --fetch-only --offline --distfiles ./distfiles
  rmdir "$cache"
  ```

  The JSON list includes the filename, local path, size and hashes of each
  source in manifest order. Use an export filesystem supporting hard links.
  An existing file must have the expected contents. Repeating an interrupted
  export rechecks the files that already arrived.
* `--offline` requires all source archives locally. With the default seed,
  it also requires a warmed Debian image and tool layer. To warm those
  separately, run the following once from this checkout.

  ```bash
  "$bin" bootstrap --arch arm --prepare-only
  "$bin" bootstrap --arch arm --prepare-only --offline --json
  ```

  `--prepare-only` works without a checkout and leaves the output workspace
  untouched. The JSON result includes the resolved image digest, target
  description and local paths to the distribution and tools. Supply the same
  `--image` and any repeated `--bootstrap-pkg NAME` options for preparation,
  builds and resumes. Extra tools are only installed for stage 1. Concurrent
  installers sharing a cache wait for the first successful installation of
  the same layer. Different tool sets can install independently.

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
  Inspect a generated recipe with, for example,
  `APKG_RECIPES=./base/.recipes apkg-build plan --bootstrap --arch arm sys-libs/zlib`.
  This selects the frozen version. The stage runner supplies additional
  variables, including `APKG_STAGE`, when executing it.

## Parallel package builds

Stage 1 normally runs in order because a job can use packages built earlier
in the same stage. In stages 2 and 3 each guest sees only the preceding
generation. Use `--package-jobs` to build up to 16 packages concurrently
in these two stages. The default is one. The Rust equivalent is
`manifest.run_with_jobs(&settings, through, resume, package_jobs)`.

```bash
# Three independent guests, each with four CPUs and its own disk.
"$bin" bootstrap --manifest run-1.toml --out-dir ./run-1 --resume \
    --package-jobs 3 -j4 --disk-size 40
```

`-j`, `--mem` and `--disk-size` apply to each guest. Without `-j` the
builder divides available CPUs among the worker slots in a parallel
stage. Allow room for concurrent compiler builds. Output from different
guests can interleave. The builder starts previously expensive jobs first
and preserves manifest order when assembling the next generation.

Each successful job updates the checkpoint immediately. When one fails,
the builder stops assigning work, waits for running guests and records
their successful outputs. Resume with the same inputs. You can reduce the
number of workers or return to one. A partial parallel stage can have
finished jobs beyond the first gap. Use a version supporting parallel
builds to resume it. The builder verifies all saved archives before
starting new jobs in that stage.

### Rebuilding from a fixed seed

Use `--fixed-seed` to repeat a build against a complete unsigned
toolchain. This lets `--package-jobs` parallelize stage 1. Every recipe
sees the same original seed, even if a replacement has finished or the
build has been resumed. By default a stage 1 replacement is visible to
all subsequent builds in that stage.

After a completed amd64 run in `./base`, build one more generation and
test for byte-identical packages. Use the same saved `run-1.toml` as
the original build. The verified run used four workers and seven CPUs
per guest.

```bash
seed=(bootstrap --arch amd64 --manifest run-1.toml --offline --unsigned-root
      --unsigned ./base/stage3 --fixed-seed --through 1 --out-dir ./rebuild)
"$bin" "${seed[@]}" --package-jobs 4 -j7
"$bin" "${seed[@]}" --verify-only --json -j4 >rebuild.json
"$bin" compare --require-identical -j4 ./base/stage3 ./rebuild/stage1
```

Keep the seed files unchanged. They must already supply every dependency.
Use the same seed options for verification and resume. The checkpoint
records the choice in `fixed_seed`. A run cannot switch modes. The planner
uses the primary source size to schedule larger packages first when no
previous build timings are available.

This is still stage 1 of a new workspace. Scripts see `APKG_STAGE=1`.
The example assumes a warm source cache and scripts that can use the
same inputs on every pass. The final comparison returns 3 on differences.
Omit `--through 1` to continue with the usual stages 2 and 3. The equivalent
library settings are `Settings::unsigned_root` and `Settings::fixed_seed`
both set to `true`, with the seed paths in `Settings::unsigned`.

## Stopping and continuing

```bash
"$bin" bootstrap --arch arm --through 1 --out-dir ./base -j8
"$bin" bootstrap --arch arm --resume --through 2 --out-dir ./base -j8
"$bin" bootstrap --arch arm --resume --out-dir ./base -j8
```

Read progress during a build or check the files after it stops. Pass the same
`--manifest` if you used a custom one.

```bash
"$bin" bootstrap --status --out-dir ./base
"$bin" bootstrap --status --json --out-dir ./base
"$bin" bootstrap --status --watch --out-dir ./base
"$bin" bootstrap --status --watch 10 --json --out-dir ./base >progress.jsonl
"$bin" bootstrap --arch arm --verify-only --through 1 --out-dir ./base
```

`--status` reads just the manifest and checkpoint, even while a writer
holds the lock. It reports the completed and total package jobs across all
three stages, archive count, recorded distribution image digest (if any)
and first unfinished job. A job in progress is still unfinished. All jobs
can be recorded before the final guest verification succeeds.

Use `--status --watch` after the checkpoint appears to follow a build.
It prints the initial snapshot, observed changes and a final snapshot when
the workspace no longer has a writer. It exits immediately for a stopped
workspace. The poll interval defaults to five seconds and accepts 1 to
3600 seconds. Several saves between polls appear as one update. With
`--json`, each line is a complete status object with an extra
`writer_active` field from a nonblocking check of the workspace lock.
The watcher exits successfully when the writer stops, even on a planned
pause or build error. Check the build command's exit status for success.

For a full default run, check both the job count and `guest_checks_passed`.
This lists stages that passed the current manifest's verification script.
A new check clears that stage's previous result before starting the guest.
The field is `null` if the manifest has no verification script. Older
checkpoints have no recorded passes until you rerun with `--resume`.
Neither `--verify-only` nor `--test-root` changes a checkpoint.

The JSON `jobs` array lists successes in manifest order, even after gaps.
It includes each successful job's wall-clock time in
milliseconds. This covers source acquisition through output hashing,
excluding distribution setup, failed attempts and guest verification.
Jobs from older checkpoints have `null` timings. With `jq` installed,
check completion and find the slowest five recorded builds as follows.

```bash
"$bin" bootstrap --status --json --out-dir ./base >progress.json
jq -e '.completed_jobs == .total_jobs and .guest_checks_passed == [1,2,3]' progress.json
jq '[.jobs[] | select(.elapsed_ms != null)] | sort_by(.elapsed_ms) | reverse[:5]' progress.json
```

Each JSON job has a `version`, a `recipe_sha256` digest and a `files` object
mapping archive filenames to their recorded SHA-256 digests. A live
`--status` report has `archives_verified: false`. Use `--verify-only --json`
after the writer stops to read and check the files under a shared lock.
That report has `archives_verified: true` and limits the jobs, counts and
guest check history to the requested stages. A failed check writes no JSON.
The guest check records always refer to the last successful tests, even in
a freshly verified archive report.

For example, to read the recorded filenames after verifying stage 1, run

```bash
"$bin" bootstrap --arch arm --out-dir ./base --through 1 --verify-only --json -j4 |
    jq -r '.jobs[] | .files | keys[]'
```

The library returns a `Status` from `Manifest::status` or
`Manifest::verify_status`.

### Limiting a build session

Use `--max-builds N` to pause after N new package builds. For example,
to build the first five packages of a new workspace, verify the saved
artifacts and continue with another five, run

```bash
"$bin" bootstrap --arch amd64 --out-dir ./batch --max-builds 5
"$bin" bootstrap --arch amd64 --out-dir ./batch --verify-only --allow-partial -j4
"$bin" bootstrap --arch amd64 --out-dir ./batch --resume --max-builds 5
```

A planned stop succeeds. A package counts once regardless of how many
archives it produces. Resumed jobs that only need verification do not
consume the limit. With `--package-jobs`, at most N new jobs start across
all workers. If a batch finishes a stage, the guest check runs before
stopping. Omit the limit on resume to finish all remaining work.

The Rust API is `Manifest::run_batch`. It returns `false` at a planned
stop and `true` when the requested final stage has passed.

### Verifying saved files

`--verify-only` requires a stopped workspace and the original target and
seed options, including any unsigned seed files. It checks the recorded
build identity, recipe order, completed jobs and archive names and digests
through the requested stage (default 3). Use `--verify-only -j4` to hash
up to four archives concurrently. The same setting applies when hashing
unsigned seeds and checking completed packages on resume. The default
is one file at a time, with a maximum of 16 workers. Output order and
seed identity do not depend on worker count. It needs no distribution cache,
distfiles, network or VM. To run the manifest's guest verification again,
use `--resume` with the appropriate `--through` value. Keep the original
checkpoint with the archives. These checks assume a trusted checkpoint.

Add `--allow-partial` to check the completed jobs in an unfinished
workspace, including successful parallel builds after a gap. In the
unfinished stage only, files with no checkpoint record are ignored.
This mode can succeed with no completed jobs. Use `--verify-only` alone
to require a complete set. `Manifest::verify_recorded` returns the number
of archives checked.

To test an independent toolchain, run the manifest's `verify` script on
the unsigned packages alone. This works after transferring a single stage
to a new machine, without `bootstrap.json` or the other generations.

```bash
"$bin" bootstrap --arch arm --test-root 3 --unsigned ./base/stage3
```

`--test-root N` sets `APKG_STAGE=N` for the guest. Specify the target and
any custom manifest or port. Only use trusted inputs. The guest runs offline
with no distribution, source downloads or checkout. Its scratch disk uses
the usual `--build-dir` and `--disk-size` options. This checks the commands
in the manifest, independently of file hashes or how the tools were built.
For the default profile this includes running newly compiled C and C++
programs and creating a SquashFS image.

A checkpoint is written after each successful package. Repeat the original
target and seed options when resuming. The builder checks the package
architecture, ABI, compiler options, seed identity, helper and epoch,
completed recipe order, source pins and exported package digests.
The first distribution job records its platform-specific image digest in
`bootstrap.json`. All jobs in stage 1 reuse that root and tool layer. When
resuming an incomplete stage 1 with a tag, supply the original tag. The
builder uses its recorded digest even if the tag has moved. Older checkpoints
with an unpinned tag and partially completed stage 1 need a fresh workspace.
Completed stage 1 jobs can still be verified without the distribution cache.
Keep the tool cache too. Package manager repositories can change if tools
have to be reinstalled.
Use a fresh workspace for checkpoints from the earlier amd64-only runner.
A change to a completed recipe requires a new workspace. You can correct a
pending recipe in a custom manifest and retry. A failed package starts
again from its sources. Unlisted SquashFS files in a completed stage are
rejected. Keep the workspace private to the run.

The default verification runs in the new generation alone, including when
stopping early. It checks tools, compiles and executes a C program using
C11 atomics and zlib and a C++ program, and exercises patchelf and mksquashfs.
It also runs `ar` and `ranlib` twice with different object modification
times and compares the resulting static archives. The default binutils
build enables deterministic archives. An older toolchain that records
timestamps in the archive index can fail this check.
If `memory_order_relaxed` is missing, check the C compiler's header
search order with `gcc -H -E -x c -include stdatomic.h /dev/null`.
The C++ compatibility header can hide the C header needed to rebuild glibc.
Checkpoints identify the inputs used and the files actually produced. There
is no requirement for byte-identical archives across generations.
To investigate differences, [compare the package trees](../README.md#comparing-rebuilds)
using `"$bin" compare ./base/stage2 ./base/stage3 -j4`.

## Short integration test

Run this from the project root. The fixture copies a small compiler runtime
from the Debian seed and rebuilds zlib from source in all three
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
"$bin" compare --require-identical -j4 ./smoke/stage3 ./smoke-again/stage3
```

The ARMv7 version below completed both three-stage runs offline using
a warm cache. All 30 archives passed checkpoint verification. The five
stage 3 files matched byte for byte across runs. Each of the six guest
tests linked and ran a static zlib client. The compiler itself comes from
the first Debian seed. This test does not rebuild GCC or glibc.

```bash
arm=(bootstrap --arch arm --manifest tests/fixtures/bootstrap-smoke.toml)
"$bin" "${arm[@]}" --prepare-only
"$bin" "${arm[@]}" --fetch-only
arm+=(--offline --disk-size 5 -j3)
"$bin" "${arm[@]}" --out-dir ./arm-first --package-jobs 2
"$bin" "${arm[@]}" --out-dir ./arm-first --verify-only
arm+=(--unsigned-root --unsigned ./arm-first/stage3)
"$bin" "${arm[@]}" --out-dir ./arm-again --package-jobs 2
"$bin" "${arm[@]}" --out-dir ./arm-again --verify-only
"$bin" compare --require-identical -j4 ./arm-first/stage3 ./arm-again/stage3
```

## Custom package lists

Pass `--manifest FILE` to replace the embedded list. Start with a copy of
[base.toml](base.toml). Supply an integer `epoch` for `SOURCE_DATE_EPOCH`,
an optional Bash `verify` script and one or more ordered `[[package]]` entries.
Each entry has `name` in category/name form, `version`, a nonempty
`outputs` array and a Bash `script`. Supply `source`, `size` and `sha256`
together for the primary HTTPS archive. Each additional file gets a
`[[package.extra_sources]]` table with its own `source`, `size` and `sha256`.
Use `URL -> filename` for a rename. Checkpoints cover all of these files.
A hand-written manifest can omit the sources for a package that builds
entirely from mounted packages, as in the smoke test.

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
