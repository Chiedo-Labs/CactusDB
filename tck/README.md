# cactusdb-tck

Conformance harness for the [openCypher TCK](https://github.com/opencypher/openCypher/tree/main/tck).

The runner discovers every scenario (outlines are expanded into one scenario per
example row), runs them against a null engine that reports everything as *unsupported*, and
enforces the **allow-list ratchet**:

- `tck/allowlist.txt` lists the scenario IDs that must pass.
- The runner exits non-zero if any allow-listed scenario fails or no longer exists.
- `--update-allowlist` only ever *adds* newly passing scenarios; removing an entry is a deliberate,
  reviewed edit.

The TCK feature files are not vendored. Fetch the pinned version with `scripts/fetch-tck.sh`
(they land in `tck/features/`, which is git-ignored). The TCK is Apache-2.0; see `NOTICE`.

```text
cargo run -p cactusdb-tck -- list
cargo run -p cactusdb-tck -- run                 # ratchet check (CI)
cargo run -p cactusdb-tck -- run --update-allowlist
```

Scenario IDs look like `clauses/match/Match1.feature::[1] Match non-existent nodes returns empty`,
with `#<n>` appended for the n-th row of a Scenario Outline's examples.

## Front-end conformance

`cactusdb-tck frontend` is independent of any engine. It extracts every query from the feature files
(including Scenario Outline rows and the parameters and procedures a scenario declares), then checks the
Cypher front end:

- every query parses and survives print-and-reparse unchanged;
- every scenario that expects a **compile-time** error gets exactly the expected error class;
- every other query (including those that fail at run time) is accepted by semantic analysis.

`tck/frontend-exceptions.txt` lists scenario ids allowed to deviate; it is empty and should stay that
way. `cactusdb-tck export-corpus DIR` writes every distinct query as a file, which seeds the fuzz corpus
(`scripts/fuzz-cypher.sh`).

```text
cargo run -p cactusdb-tck -- frontend
cargo run -p cactusdb-tck -- export-corpus /tmp/tck-corpus
```

## Engine conformance

`cactusdb-tck engine` runs every scenario against `cactusdb-graph`: it builds the scenario's graph
(`Background`, `having executed`, named graphs from `third_party/openCypher/tck/graphs`), runs the
query with its parameters and compares the result table (in order or in any order, optionally
ignoring list element order; nodes, relationships and paths compare by labels/type and properties,
temporal values by their text), the side effects, or the expected error class and detail.
Side effects are compared in full: all eight counters (`+/-nodes`, `+/-relationships`,
`+/-properties`, `+/-labels`), and a counter the scenario does not list must be zero. They are *net*
changes of the statement. Scenarios the engine cannot run (procedures, `EXISTS { }`)
are reported as *unsupported* and count as not passing. The ratchet file is `tck/engine-allowlist.txt`.

```text
scripts/tck-engine.sh                       # ratchet check
scripts/tck-engine.sh --report FILE         # PASS/FAIL/UNSUP line per scenario
scripts/tck-engine.sh --update-allowlist    # add newly passing scenarios
```

The runner needs GraphBLAS (see `docs/howto/building-graphblas.md`) because it links the engine.
