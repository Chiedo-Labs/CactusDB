//! The openCypher front end of CactusDB: lexer, parser, AST, pretty-printer and semantic
//! analysis. Pure Rust, no runtime dependencies, and independent of any storage engine.
//!
//! * [`parse`] turns query text into a [`Query`] (the full openCypher 9 grammar, with spans);
//!   failures are located [`ParseError`]s with an [`ErrorClass`], a message and suggestions.
//! * [`parse_statement`] additionally accepts `EXPLAIN` / `PROFILE` prefixes and the schema
//!   commands (`CREATE INDEX`, `CREATE CONSTRAINT`, `DROP ...`, `SHOW ...`); see [`Statement`].
//! * [`to_cypher`] prints an AST back as openCypher; the round trip is checked by tests.
//! * [`analyze`] runs scoping, clause-composition, type-inference, aggregation and parameter
//!   checks and reports the same error type, with classes that match the openCypher TCK.
//!
//! ```
//! use cactusdb_cypher::{analyze, parse, AnalyzeOptions};
//!
//! let query = parse("MATCH (a:Person)-[:KNOWS]->(b) WHERE b.age > 30 RETURN b.name AS name")?;
//! let info = analyze(&query, &AnalyzeOptions::default())?;
//! assert_eq!(info.columns, ["name"]);
//!
//! // Errors are located and classified.
//! let err = analyze(&parse("RETURN missing")?, &AnalyzeOptions::default()).unwrap_err();
//! assert_eq!(err.class.tck_name(), "UndefinedVariable");
//! # Ok::<(), cactusdb_cypher::ParseError>(())
//! ```
//!
//! # Stability
//!
//! The crate is `0.x`: the AST is shaped to grow (see the module docs of [`ast`]), enums are
//! `non_exhaustive`, and error *messages* are not part of the API; [`ErrorClass`] values are.

pub mod ast;
mod autoparam;
mod error;
mod functions;
mod lexer;
mod parser;
mod printer;
mod semantic;
mod statement;
mod types;

/// Stack accounting. Recursive passes compare the current stack position with the position at
/// entry and fail with an error instead of overflowing, whatever the build profile's frame sizes.
pub(crate) mod stack {
    /// An address near the current stack pointer.
    pub(crate) fn here() -> usize {
        let marker = 0u8;
        std::hint::black_box(&marker) as *const u8 as usize
    }

    /// Bytes of stack used since `base` (the stack grows down on all supported targets, but the
    /// distance is symmetric anyway).
    pub(crate) fn used(base: usize) -> usize {
        base.abs_diff(here())
    }
}

pub use ast::*;
pub use autoparam::{AutoLiteral, Parameterized, parameterize};
pub use error::{Diagnostic, ErrorClass, ErrorKind, ParseError, Span};
pub use functions::{FunctionSig, StaticType, builtin_functions};
pub use parser::{MAX_EXPR_DEPTH, MAX_NESTING, parse, parse_expression};
pub use printer::{expr_to_cypher, to_cypher};
pub use semantic::{Analysis, AnalyzeOptions, ProcedureSig, analyze, analyze_with_source};
pub use statement::{
    ConstraintKind, IndexKind, SchemaCommand, SchemaTarget, Statement, parse_statement,
};

/// The openCypher grammar version this crate targets.
pub const TARGET_GRAMMAR: &str = "openCypher 9 (TCK-aligned)";

/// Debug text of an AST with every span replaced by `Span`, for structural comparisons in tests
/// and tools. Not a stable format.
#[doc(hidden)]
pub fn structural_debug(query: &Query) -> String {
    let s = format!("{query:?}");
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(i) = rest.find("Span { start: ") {
        out.push_str(&rest[..i]);
        out.push_str("Span");
        match rest[i..].find('}') {
            Some(j) => rest = &rest[i + j + 1..],
            None => {
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_grammar_is_set() {
        assert!(!TARGET_GRAMMAR.is_empty());
    }
}
