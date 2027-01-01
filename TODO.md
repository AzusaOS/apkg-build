# Integration coverage to add

- Complete an ordered run of all 90 bootstrap jobs with one pinned
  manifest on amd64 KVM and repeat with an unsigned ARMv7 seed.
  The [bootstrap guide](bootstrap/README.md) records stage 1, individual
  offline rebuilds and the short three-stage tests.
- Exercise the Python and Perl engines against a distribution of Azusa
  packages that supplies multiple runtime versions. The offline guest
  suite covers helper fixtures, versioned Perl docs and the Python organizer.
  The current recipes checkout supplies only one runtime per language.
