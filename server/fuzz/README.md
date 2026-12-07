# Fuzzing the Bolt decoders

Three [cargo-fuzz](https://rust-fuzz.github.io/book/cargo-fuzz.html) targets (nightly Rust):

| Target | Property |
| --- | --- |
| `packstream` | the PackStream decoder never panics, overflows the stack or over-allocates; whatever decodes re-encodes to the same bytes; parameter conversion never panics |
| `message` | parsing any client message never panics |
| `framing` | chunk reassembly (at any chunk boundary) and the handshake never panic |

`server/tests/robustness.rs` checks the same properties on stable with a deterministic mutation
fuzzer that runs under `cargo test`.

```sh
cargo install cargo-fuzz
scripts/fuzz-server.sh packstream 600     # target, seconds
```
