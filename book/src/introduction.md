# Introduction

[CactusDB](https://chiedo-labs.github.io/CactusDB/) is an open-source property graph database written in Rust. It stores graph topology in sparse matrices and executes queries with [GraphBLAS](https://graphblas.org/)-style semiring operations. Its query language targets the [openCypher](https://opencypher.org/) specification, and clients connect over the [Bolt](https://neo4j.com/docs/bolt/current/bolt/) protocol, so the official [Neo4j drivers](https://neo4j.com/docs/bolt/current/neo4j-drivers/) work.

> **CactusDB is an experimental project. Production-critical use is not yet recommended.** This book mostly describes what already works (based on the latest release).

## Who this book is for

- **Application developers** who will run Cypher queries from Python, Java, JavaScript, Go, or Rust.
- **Client and tooling authors** who need to know exactly which Bolt versions and error behavior to expect.
- **Contributors**, who should also read the architecture decision records in the repository (`docs/adr`).

## Target use cases

Fraud detection and analysis, knowledge graphs for AI/LLM applications, and agent memory / GraphRAG.
