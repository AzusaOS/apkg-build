# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.4](https://github.com/AzusaOS/apkg-build/compare/v0.6.3...v0.6.4) - 2027-01-01

### Added

- rebuild concurrently against a fixed unsigned toolchain from the first job
- follow live bootstrap checkpoints in text or JSON lines
- pin ordinary build timestamps and compare indexed runtime packages across cache states
- export an extended bootstrap with libxcrypt, Texinfo and gettext
- report verified bootstrap archives and per-job digests in JSON
- compare saved SquashFS inventories and enforce byte-identical results
- pause bootstrap after a build limit and verify partial workspaces
- expose Repology comparisons, cache age and a CI exit status
- parallelize independent bootstrap rebuilds and resume out-of-order successes
- select exact Python and Perl runtimes and check every module output
- export pinned bootstrap subsets and test their offline zlib builds on additional targets
- compare package trees, hard links and extended attributes across rebuilds
- show package timings and successful guest checks in bootstrap status
- run offline bootstrap guest verification on a standalone unsigned toolchain
- warm distribution seeds without a checkout and serialize cold tool installs per layer
- describe built-in targets, custom ports and planned bootstrap inputs as JSON
- inspect SquashFS packages and verify file contents without mounting them
- export verified recipe and bootstrap sources for offline use
- read live bootstrap progress and verify completed archives without a guest
- retain guest recipe changes across commands for the lifetime of one build
- prefetch static recipe sources and verify offline caches and distfile directories
- expose structured build plans and typed engine steps through the API and plan --json
- check whole recipe trees across versions and target matrices with JSON results
- report local recipe failures and add offline and JSON upstream comparisons
- preview unsigned roots and honor local recipes in standalone shells

### Fixed

- rebuild the extended GCC Info menu after parallel installs
- require zlib and libxcrypt when building extended Python subsets
- match build parallelism to guest CPU limits and reject memory overflow
- honor the single-worker default in bulk source cache checks
- merge Repology cache updates from overlapping reports
- enable deterministic binutils archives and verify reproducible static libraries
- apply recipe expansion rules to version slices and lengths when freezing bootstrap pins
- package the glibc RPC database and discard the staging loader cache
- diagnose multiple unpackaged installation paths in a single build
- build GMP 6.3 in GNU C17 mode for the GCC 15 bootstrap
- make the embedded Perl configuration time follow SOURCE_DATE_EPOCH
- configure Perl for glibc when the unsigned bootstrap has only the C locale
- install the bootstrap Perl runtime without stray manual pages and verify its modules
- handle closed pipes without panics and report stdout write failures
- load portable unsigned packages and prefer exact platforms at equal versions
- make generated stage recipes inspectable without a version override
- normalize Python module paths and recognize versioned Perl documentation
- reject ignored engine fields and malformed hashes while preserving explicit refresh
- pin stage one to one image manifest through partial resumes and reuse its prepared root
- select the ARMv6 ABI in current linux32 recipe helpers
- validate directly deserialized bootstrap manifests before any side effects
- mount compressed packages directly for post_load and avoid redundant archiving
- retry failed mirror uploads only for verified matching sources
- expand version slices and dependency arguments and retain shell-only expressions
- use current package versions and merge shared directories in unsigned roots
- validate and stage archive sets before publication and catch unclaimed installs
- propagate hook and source failures and derive download names from URL paths

### Other

- record the ordered extended bootstrap and corrected GCC rebuilds
- show how to reproduce the complete amd64 generation byte for byte
- record all 90 pinned amd64 builds and the stage comparison
- record recovered manuals, message catalogs and Python module in the extended root
- share a bounded worker pool across bulk recipe checks
- reproduce the offline ARMv7 bootstrap and unsigned reseed checks
- omit repeated debug data from the extended gettext tools
- exercise indexed Azusa runtimes on demand and ship the offline test
- share identical bootstrap transfers and exports across recipes
- merge sorted archive entries directly when comparing payloads
- hash unsigned seeds and saved bootstrap archives concurrently
- verify, fetch and export recipe sources concurrently with stable metadata
- verify matching SquashFS payloads once per comparison
- record verified bootstrap coverage and save exact manifests for long runs
- check ARMv6 and AArch64 cold seeds and assert target ELF interpreters
- verify SquashFS packages concurrently and skip unused per-file hashes
- catch broken C atomics headers before rebuilding glibc with an unsigned seed
- add optional cold ARMv7 and i386 installation and offline compiler checks
- share offline checks across equivalent targets and skip unrecorded hashes
- verify and prefetch bootstrap inputs concurrently with ordered diagnostics
- ship bootstrap guides and examples and exercise interrupted builds in weekly CI
- skip unused secondary hashes on strict and staged downloads
- parse YAML once and skip unused git lookups and command rendering during checks
- avoid recursive glob retries and compare version components without allocating

## [0.6.3](https://github.com/AzusaOS/apkg-build/compare/v0.6.2...v0.6.3) - 2027-01-01

### Other

- Bump nixvm to 0.1.3

## [0.6.2](https://github.com/AzusaOS/apkg-build/compare/v0.6.1...v0.6.2) - 2026-12-28

### Other

- Bump nixvm to 0.1.2

## [0.6.1](https://github.com/AzusaOS/apkg-build/compare/v0.6.0...v0.6.1) - 2026-12-27

### Other

- Mount the bare package tree at /pkg/.main-ro, Azusa's fallback, in place of /.apkg-host/main

## [0.6.0](https://github.com/AzusaOS/apkg-build/compare/v0.5.0...v0.6.0) - 2026-12-25

### Other

- Narrow the public API to what is documented, and guard its promises
- Bump nixvm to 0.0.19 (apkg 0.1.2) so unsigned packages' provides are answered, and mount the bare package tree at /.apkg-host/main
- Report and verify the frozen version in the standalone patchelf build
- Verify bootstrap recipe drift weekly and document offline manifest refresh
- Freeze bootstrap versions, sources and checksums from local recipes for standalone builds
- Document unsigned ARM bootstrap, new ports and verified target coverage
- Define compatible bootstrap ports from TOML and preserve their target across stages
- Run three-stage bootstrap and unsigned roots on every nixvm guest ABI

## [0.5.0](https://github.com/AzusaOS/apkg-build/compare/v0.4.0...v0.5.0) - 2026-12-14

### Other

- Document offline bootstrap and run the three-stage zlib smoke test in the guest suite
- Keep bootstrap seed identities portable on fullrust and use the C locale for unsigned roots
- Add resumable three-stage amd64 bootstrap from pinned sources and unsigned guest roots

## [0.4.0](https://github.com/AzusaOS/apkg-build/compare/v0.3.0...v0.4.0) - 2026-12-13

### Other

- Translate legacy Debian and SourceForge mirrors and retain repeated shell downloads
- Document inspection, source verification, migration safeguards, guest support and integration tests
- Permit explicit no-output jobs and test offline CLI status and strict output requirements
- Expose check, plan, strict builds, hash refresh and conversion previews with meaningful exit status
- Validate source declarations and output sets before starting builds and share selection with refresh
- Show ignored scripts, conflicting outputs and metadata differences during dry runs
- Check declared subpackage sets and verify strict output versions and target platforms
- Isolate concurrent VM runs and apply offline and architecture settings across roots
- Compare numeric recipe revisions separately from upstream letter suffixes
- Allow conversion and migration review copies in a separate output tree
- Map shell finalization flags to TOML options and defer conditional flags to hooks
- Keep shell operators and explicit Make job limits in hooks and strip real comments from arguments
- Exercise offline guest builds, conversion and package aliases in Debian fixtures
- Preserve dynamic skipsymlinks and libtool settings on hook exit
- Honor Azusa cache and host package settings, avoid host fetches offline
- Clean failed tools layers and test concurrent and interrupted package exports
- Support 32-bit ARM with legacy architecture helpers in the guest overlay
- Honor SKIPSYMLINKS and KEEP_LA_FILES in the evaluated build environment
- Resolve unsigned version prefixes naturally and refresh package links when loading archives
- Report invalid unsigned and root filesystems before executing guest commands
- Enforce offline bootstrap and guest networking, normalize architecture names
- Validate staged outputs for script and TOML builds, split docs and fonts
- Verify downloads before caching, merge hash records under lock and require explicit source uploads
- Preview conversions, protect existing recipes and publish checked metadata before switching formats
- Expose offline recipe checks and previews of the selected build plan
- Preserve YAML version spellings and read legacy make recipes without losing flags
- Distinguish unknown upstream status from current and cache successful fallbacks
- Resolve recipe rules, YAML timestamps and patch globs before starting the guest
- Expand engine commands and generated CMake rules after pre-hooks run
- Coordinate recipe writes with a package lock and independently staged files
- Order prereleases before releases, pick the latest listed version and honor --script strictly
- Keep the install target when make or ninja options take operands
- Export SquashFS files atomically and skip in-place daemon copies
- Fail failed extractions and empty builds, honor offline checkout and clarify bootstrap flags

## [0.3.0](https://github.com/AzusaOS/apkg-build/compare/v0.2.2...v0.3.0) - 2026-12-13

### Other

- arm bootstrap now waits on nixvm#39 (speed), not #37
- nixvm 0.0.17, fstool 0.6.1; drop the nixvm#35/#36 workarounds
- Bootstrap mode: build on a Debian (or other) root without apkg
- Builds write to an ext4 disk image, never to host directories
- build.toml downloads fall back to Gentoo's distfiles mirrors
- scripts to engine settings, or kept whole as a script hook
- link libraries into dev and lib to lib64, as the scripts do
- hooks with the scripts' helpers, more engines and sources
- build.toml conditionals: negation, alternatives and globs
- Guest root writes in read-only directories

## [0.2.2](https://github.com/AzusaOS/apkg-build/compare/v0.2.1...v0.2.2) - 2026-12-12

### Other

- nixvm 0.0.16
- how build.toml patches are found and applied
- Build build.yaml recipes as they are

## [0.2.1](https://github.com/AzusaOS/apkg-build/compare/v0.2.0...v0.2.1) - 2026-12-10

### Other

- Release binaries for i686 and armv7 too
- build against unsigned packages not released yet

## [0.2.0](https://github.com/AzusaOS/apkg-build/compare/v0.1.0...v0.2.0) - 2026-12-10

### Other

- nixvm 0.0.14: drop the readlink and O_APPEND workarounds
