# Integration coverage to add

- Complete the full GCC and glibc profile on amd64 KVM and an
  unsigned ARMv7 seed. The short three-stage tests use an existing compiler.
- Exercise cold ARMv7 Debian tool installation and cache reuse in CI.
  Local ARMv7 import and hook tests used an unsigned root.
- Exercise the Python and Perl engines against a distribution of Azusa
  packages that supplies multiple runtime versions. Both engines are
  implemented. Check each emitted module archive and its runtime suffix.
