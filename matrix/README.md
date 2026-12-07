# cactusdb-matrix

**Internal crate. The API is unstable and not covered by semver guarantees before 1.0.**

A deliberately small, *safe* abstraction over the sparse linear-algebra operations the engine needs. M1 provides matrices and vectors of two element kinds (`bool`, `u64`), `mxm`, `vxm`, and two semirings (`ANY.SECOND` to gather stored relationship cells, `ANY.PAIR` for structure-only reachability). Masks, descriptors, and per-query thread contexts arrive with the milestones that need them.

The backend wraps SuiteSparse:GraphBLAS through `cactusdb-sys`; this crate and `cactusdb-sys` are the only places `unsafe` is allowed. Matrices are `Send` but not `Sync` (see the crate docs).

Binaries and tests that use it must link GraphBLAS: enable `vendored` or `system`, or use `scripts/test-native.sh`.
