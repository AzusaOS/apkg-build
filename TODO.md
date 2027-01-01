# Integration coverage to add

- Run all 90 bootstrap jobs on ARMv7 with an unsigned seed. The
  [bootstrap guide](bootstrap/README.md) records the full amd64 run
  and the shorter ARMv7 tests with a copied compiler.
- Run all 99 jobs of the optional [extended toolchain](bootstrap/README.md#extended-toolchain)
  in order and compare the verified stage 2 and stage 3 inventories.
