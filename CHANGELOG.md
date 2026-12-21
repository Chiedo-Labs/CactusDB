# Changelog

All notable changes to CactusDB are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0] - 2026-12-21

### Changed

- **The `cactusdb` command moved to a new crate, `cactusdb-cli`**.
- The binary is still called `cactusdb`; the image, the release archives and every command are unchanged.
- **Build with `-p cactusdb-cli`** (was `-p cactusdb-server`).
- The shell's connection-string test now starts a real `cactusdb serve` process.

## [0.1.1] - 2026-12-08

### Fixed

- Report a Neo4j-compatible agent string, so the official Java driver accepts it.
- Sizing of the parser's stack budget for unoptimized builds.
- Release workflow now uses an updated macOS Intel runner.

## [0.1.0] - 2026-12-07

### Added

- Initial public release of CactusDB.
- Rust-based graph database server.
- Cypher query language support.
- Sparse-matrix-based graph processing engine.
- Production and development Docker image profiles.
- Docker images published for Linux AMD64 and ARM64.
- TLS and authentication support in the production server configuration.
- Initial project documentation, including the user guide and Rust API documentation.
- Initial Rust crate publication: `cactusdb-cypher`.

### Security

- Production Docker configuration enables TLS and authentication by default.
- Initial administrator credentials are generated during first-time initialization.

---

[Unreleased]: https://github.com/Chiedo-Labs/CactusDB/compare/v0.1.1...HEAD
[0.1.1]: https://github.com/Chiedo-Labs/CactusDB/releases/tag/v0.1.0...v0.1.1
