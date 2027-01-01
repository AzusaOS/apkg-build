# Integration coverage to add

- Complete the full GCC and glibc profile on amd64 KVM and an
  unsigned ARMv7 seed. The short three-stage tests use an existing compiler.
- Extend the optional cold 32-bit guest job to cover ARMv6 with a
  compatible seed. The current job exercises ARMv7 and 386.
- Exercise the Python and Perl engines against a distribution of Azusa
  packages that supplies multiple runtime versions. The offline guest
  suite covers helper fixtures, versioned Perl docs and the Python organizer.
  The current recipes checkout supplies only one runtime per language.
