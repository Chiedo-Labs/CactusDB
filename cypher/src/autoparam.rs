//! Literal auto-parameterization, for plan caching.
//!
//! Two queries that differ only in their constants (`WHERE n.id = 5`, `WHERE n.id = 6`) should
//! share a plan. [`parameterize`] rewrites the *text* of a query, replacing eligible literals by
//! parameters (`$__a0`, `$__a1`, ...), and returns a cache key together with the literals'
//! values, so an engine can plan the rewritten query once and bind the values per execution.
//!
//! A literal is replaced only where that cannot change what the query means or how its result
//! columns are named:
//!
//! * only in `MATCH`, `WHERE`, `MERGE`, `CREATE`, `SET`, `DELETE`, `REMOVE`, `UNWIND` clauses
//!   (not in `RETURN`/`WITH` items, whose text names result columns, nor `ORDER BY`, whose
//!   expressions are matched against them, nor `SKIP`/`LIMIT`);
//! * never in the bounds of a variable-length relationship (`*1..3`);
//! * never `null`, `true` or `false`;
//! * not at all when the query contains a subquery body (`CALL { }`, `EXISTS { }`).
//!
//! Clause keywords are recognized only outside brackets, so a `WHERE` inside a list
//! comprehension in a `RETURN` item does not switch parameterization on.

use crate::lexer::{Tok, lex};

/// The value of a replaced literal.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum AutoLiteral {
    /// An integer.
    Int(i64),
    /// A float.
    Float(f64),
    /// A string.
    Str(String),
}

/// A query with its eligible literals replaced by parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct Parameterized {
    /// The rewritten query text.
    pub text: String,
    /// Identifies the rewritten query and the kinds of its literals: two queries with the same
    /// key can run the same plan.
    pub key: String,
    /// `(parameter name, value)`, in order of appearance.
    pub literals: Vec<(String, AutoLiteral)>,
}

#[derive(Clone, Copy, PartialEq)]
enum Ctx {
    On,
    Off,
}

/// Rewrites `source`, or returns `None` when there is nothing to replace or the query is not
/// eligible.
pub fn parameterize(source: &str) -> Option<Parameterized> {
    let toks = lex(source).ok()?;
    let mut ctx = Ctx::Off;
    let mut depth = 0i32;
    let mut out = String::with_capacity(source.len() + 16);
    let mut last = 0usize;
    let mut literals: Vec<(String, AutoLiteral)> = Vec::new();
    let mut kinds = String::new();
    for (i, t) in toks.iter().enumerate() {
        match &t.tok {
            Tok::LParen | Tok::LBracket => depth += 1,
            Tok::RParen | Tok::RBracket => depth -= 1,
            Tok::LBrace => {
                depth += 1;
                // A subquery body: leave the query alone.
                if i > 0
                    && let Tok::Word {
                        text,
                        quoted: false,
                    } = &toks[i - 1].tok
                    && ["CALL", "EXISTS", "COUNT", "COLLECT"]
                        .iter()
                        .any(|k| text.eq_ignore_ascii_case(k))
                {
                    return None;
                }
            }
            Tok::RBrace => depth -= 1,
            Tok::Word {
                text,
                quoted: false,
            } if depth == 0 => {
                let up = text.to_ascii_uppercase();
                match up.as_str() {
                    "MATCH" | "WHERE" | "MERGE" | "CREATE" | "SET" | "DELETE" | "REMOVE"
                    | "UNWIND" | "ON" => ctx = Ctx::On,
                    "RETURN" | "WITH" | "ORDER" | "SKIP" | "LIMIT" | "CALL" | "YIELD" | "UNION"
                    | "FOREACH" | "USING" | "LOAD" | "EXPLAIN" | "PROFILE" | "SHOW" | "DROP" => {
                        ctx = Ctx::Off
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        if ctx != Ctx::On {
            continue;
        }
        let lit = match &t.tok {
            Tok::Int(v) => i64::try_from(*v).ok().map(|v| (AutoLiteral::Int(v), 'i')),
            Tok::Float(f) => Some((AutoLiteral::Float(*f), 'f')),
            Tok::Str(s) => Some((AutoLiteral::Str(s.clone()), 's')),
            _ => None,
        };
        let Some((value, kind)) = lit else { continue };
        // Bounds of a variable-length relationship.
        let prev = i.checked_sub(1).map(|j| &toks[j].tok);
        let next = toks.get(i + 1).map(|t| &t.tok);
        if matches!(prev, Some(Tok::Star | Tok::DotDot)) || matches!(next, Some(Tok::DotDot)) {
            continue;
        }
        let name = format!("__a{}", literals.len());
        out.push_str(&source[last..t.span.start]);
        out.push('$');
        out.push_str(&name);
        last = t.span.end;
        literals.push((name, value));
        kinds.push(kind);
    }
    if literals.is_empty() {
        return None;
    }
    out.push_str(&source[last..]);
    let key = format!("{out}\u{1}{kinds}");
    Some(Parameterized {
        text: out,
        key,
        literals,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(q: &str) -> Parameterized {
        parameterize(q).unwrap_or_else(|| panic!("nothing to parameterize in {q}"))
    }

    #[test]
    fn replaces_constants_in_matching_clauses() {
        let a = p("MATCH (n:P {id: 5}) WHERE n.age > 30 AND n.name = 'x' RETURN n.name");
        assert_eq!(
            a.text,
            "MATCH (n:P {id: $__a0}) WHERE n.age > $__a1 AND n.name = $__a2 RETURN n.name"
        );
        assert_eq!(a.literals[0].1, AutoLiteral::Int(5));
        assert_eq!(a.literals[2].1, AutoLiteral::Str("x".into()));
        let b = p("MATCH (n:P {id: 6}) WHERE n.age > 31 AND n.name = 'y' RETURN n.name");
        assert_eq!(a.key, b.key, "same shape, same plan");
        let c = p("MATCH (n:P {id: 6.5}) WHERE n.age > 31 AND n.name = 'y' RETURN n.name");
        assert_ne!(a.key, c.key, "a float is a different kind");
    }

    #[test]
    fn leaves_projections_limits_and_bounds_alone() {
        assert!(parameterize("RETURN 1 AS x").is_none());
        assert!(parameterize("MATCH (n) RETURN n LIMIT 10").is_none());
        let q = p("MATCH (a)-[:R*1..3]->(b) WHERE b.x = 2 RETURN b.x + 1 AS y ORDER BY y LIMIT 5");
        assert_eq!(
            q.text,
            "MATCH (a)-[:R*1..3]->(b) WHERE b.x = $__a0 RETURN b.x + 1 AS y ORDER BY y LIMIT 5"
        );
        let q = p("MATCH (n) WITH n, 7 AS k WHERE n.x > 3 RETURN n, k");
        assert!(q.text.contains("7 AS k") && q.text.contains("$__a0"));
    }

    #[test]
    fn a_where_inside_brackets_does_not_switch_it_on() {
        assert!(parameterize("MATCH (n) RETURN [x IN n.l WHERE x > 5 | x] AS ys").is_none());
    }

    #[test]
    fn subqueries_and_overflowing_ints_are_left_alone() {
        assert!(
            parameterize("MATCH (n) WHERE EXISTS { MATCH (n)-->(m) WHERE m.x = 1 } RETURN n")
                .is_none()
        );
        assert!(parameterize("MATCH (n) WHERE n.x = -9223372036854775808 RETURN n").is_none());
    }

    #[test]
    fn writes_are_parameterized() {
        let q = p("CREATE (:P {id: 1, name: 'a'})");
        assert_eq!(q.literals.len(), 2);
    }
}
