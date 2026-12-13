# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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
