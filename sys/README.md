# cactusdb-sys

**Internal crate. The API is unstable.** FFI declarations for the subset of the SuiteSparse:GraphBLAS C
API that CactusDB uses, plus the build script that locates or builds the library.

The declarations are **generated** by bindgen from the pinned `GraphBLAS.h` into `src/bindings.rs`,
for the names in `bindings.allowlist`. bindgen is a development tool, not a build
dependency: the output is committed and CI checks that it is current. To add a function, add a line
to the allowlist and run `scripts/regen-graphblas-bindings.sh` (see `docs/howto/building-graphblas.md`).
`src/lib.rs` adds the compile-time ABI assertions and `verify_library_version()`.

## Modes

| Feature    | What happens                                                                          |
|------------|---------------------------------------------------------------------------------------|
| *(none)*   | Nothing is built or linked. The crate still compiles (useful for CI of other crates).  |
| `vendored` | Builds GraphBLAS with CMake from the directory in `CACTUSDB_GRAPHBLAS_SRC`.           |
| `system`   | Links an installed library (`CACTUSDB_GRAPHBLAS_PREFIX` or the default linker path).   |
| `compact`  | With `vendored`: skip FactoryKernels. Fast to build, slow to run. Development only.    |
| `openmp`   | Use OpenMP inside GraphBLAS (on macOS, `brew install libomp`).                        |

Fetch the pinned GraphBLAS source with `scripts/fetch-graphblas.sh`.

## Environment variables

- `CACTUSDB_GRAPHBLAS_SRC`: GraphBLAS source checkout (vendored mode).
- `CACTUSDB_GRAPHBLAS_BUILD_DIR`: reuse a CMake build directory (CI caching); default is under `OUT_DIR`.
- `CACTUSDB_GRAPHBLAS_PREFIX`: install prefix containing `lib/` (system mode, or prebuilt vendored).
- `CACTUSDB_OMP_LIB_DIR`: extra library search path for the OpenMP runtime (for example Homebrew's `libomp`).
