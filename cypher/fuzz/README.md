# Fuzzing the Cypher front end

Three [cargo-fuzz](https://rust-fuzz.github.io/book/cargo-fuzz.html) targets (nightly Rust):

| Target | Property |
| --- | --- |
| `parse` | the lexer and parser never panic or overflow the stack; every error renders |
| `roundtrip` | whatever parses prints back to text that parses to the same tree |
| `analyze` | semantic analysis never panics on anything the parser accepts |

The same properties are checked on stable by `tests/robustness.rs` (a deterministic mutation
fuzzer that runs with `cargo test`) and `tests/roundtrip.rs` (property tests).

## Running

```sh
cargo install cargo-fuzz
scripts/fuzz-cypher.sh parse 600        # target, seconds
```

The script seeds the corpus with every query of the openCypher TCK (`cactusdb-tck
export-corpus`, about 3,000 distinct queries) plus `fuzz/seeds/`, and uses `fuzz/cypher.dict`.
The corpus lives in `fuzz/corpus/` and is not committed.

CI runs all three targets nightly (`.github/workflows/fuzz.yml`, 10 minutes each by default);
a crash uploads the reproducer as a build artifact. A crashing input should become a regression
test in `tests/robustness.rs` or `tests/grammar.rs` together with the fix.
