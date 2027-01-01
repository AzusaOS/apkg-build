# Integration coverage to add

- Run all 90 bootstrap jobs on ARMv7 with an unsigned seed. The
  [bootstrap guide](bootstrap/README.md) records the full amd64 run
  and the shorter ARMv7 tests with a copied compiler.
- Repeat the [extended toolchain](bootstrap/README.md#extended-toolchain)
  run with the corrected GCC menu step throughout. The first 99-job
  run used an unsigned seed. Try a Debian seed and compare stage 3
  to one more generation built with `--fixed-seed`.
