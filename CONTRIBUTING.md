# Contributing to CactusDB

Thank you for helping! This project is still at an early stage (experimental), so the most valuable contributions right now might be:

- review of the [ADRs](docs/adr/README.md), especially from folks who are already a bit knowledgeable with database systems
- code and architecture/design reviews
- running examples with existing Neo4j drivers (and reporting any unexpected behaviours)

But, of course, other types of contributions are equally welcome!

## Developer Certificate of Origin (DCO)

Contributions are accepted under the project license (MIT OR Apache-2.0) with a [DCO](https://developercertificate.org/) sign-off. Add it to every commit:

```text
git commit -s -m "your message"
```

This appends a `Signed-off-by: Your Name <you@example.com>` line. A CI check (`scripts/check-dco.sh`) rejects pull requests with unsigned commits. To fix existing commits: `git rebase --signoff origin/main`.

## Setup

- Rust: `rustup` picks up `rust-toolchain.toml` (stable, with rustfmt and clippy).
- Check everything before you push: `scripts/ci-local.sh` (needs `cargo-deny`). Add `CACTUSDB_NATIVE=1` to also build GraphBLAS and run the engine, matrix and benchmark tests (several minutes the first time). The engine crates cannot link without GraphBLAS, so a plain `cargo test` does not cover them: use `scripts/test-native.sh`.
- The engine and the benchmarks need CMake and an OpenMP runtime. On macOS: `brew install cmake libomp` and `export CACTUSDB_OMP_LIB_DIR=$(brew --prefix libomp)/lib`. Details: [building-graphblas.md](docs/howto/building-graphblas.md).
- Windows is not supported yet.

## Pull requests

- Keep changes focused; one logical change per commit.
- Add or update tests. The TCK allow-list may only grow; removing an entry needs explicit review.
- Architectural changes need an ADR (copy `docs/adr/0000-template.md`).
- `unsafe` code is only allowed in the FFI (and later JIT) crates, with a `// SAFETY:` comment.
- Be kind.
