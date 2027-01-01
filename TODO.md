# Integration coverage to add

- Complete an ordered run of all 90 bootstrap jobs with one pinned
  manifest on amd64 KVM and repeat with an unsigned ARMv7 seed.
  The [bootstrap guide](bootstrap/README.md) records stage 1, individual
  offline rebuilds and the short three-stage tests.
- Run all 99 jobs of the optional [extended toolchain](bootstrap/README.md#extended-toolchain)
  in order and compare the verified stage 2 and stage 3 inventories.
