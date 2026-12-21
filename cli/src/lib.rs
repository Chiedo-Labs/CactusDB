//! The code behind the `cactusdb` command that other crates may want: the interactive shell.
//!
//! The command itself (`serve`, `shell`, `user`, `check-config`, `build-info`, `healthcheck`) is the
//! binary of this package, `src/main.rs`. The server it runs is the `cactusdb-server` library.

#![deny(missing_docs)]

pub mod repl;
