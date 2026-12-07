//! Graph administration statements: `CREATE GRAPH`, `DROP GRAPH`, `SHOW GRAPHS`.
//!
//! They are not Cypher, so the engine never sees them: the session recognizes them before a
//! statement reaches the engine, the way Neo4j handles `CREATE DATABASE` and `SHOW DATABASES`.
//! `DATABASE` and `DATABASES` are accepted for `GRAPH` and `GRAPHS`, so Neo4j-flavoured tooling
//! works. They run only as auto-commit statements, not inside an explicit transaction.

/// A parsed graph command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphCmd {
    /// `CREATE GRAPH name [IF NOT EXISTS]`
    Create {
        /// The graph name as written.
        name: String,
        /// `IF NOT EXISTS` was given.
        if_not_exists: bool,
    },
    /// `DROP GRAPH name [IF EXISTS]`
    Drop {
        /// The graph name as written.
        name: String,
        /// `IF EXISTS` was given.
        if_exists: bool,
    },
    /// `SHOW GRAPHS` (or `SHOW GRAPH name`)
    Show {
        /// Only this graph.
        name: Option<String>,
    },
}

fn unquote(t: &str) -> String {
    t.trim_matches('`').to_string()
}

/// `None` if `text` is not a graph command (it is then ordinary Cypher); `Some(Err(..))` if it
/// starts like one but is malformed.
pub fn parse(text: &str) -> Option<Result<GraphCmd, String>> {
    let t = text.trim().trim_end_matches(';').trim();
    let words: Vec<&str> = t.split_whitespace().collect();
    let up = |i: usize| words.get(i).map(|w| w.to_ascii_uppercase());
    let kind = |i: usize| match up(i).as_deref() {
        Some("GRAPH" | "DATABASE") => Some(false),
        Some("GRAPHS" | "DATABASES") => Some(true),
        _ => None,
    };
    match up(0).as_deref() {
        Some("CREATE") if kind(1) == Some(false) => {
            let Some(name) = words.get(2) else {
                return Some(Err("CREATE GRAPH needs a name".into()));
            };
            let rest: Vec<String> = words[3..].iter().map(|w| w.to_ascii_uppercase()).collect();
            let if_not_exists = match rest.as_slice() {
                [] => false,
                [a, b, c] if a == "IF" && b == "NOT" && c == "EXISTS" => true,
                _ => return Some(Err("expected CREATE GRAPH <name> [IF NOT EXISTS]".into())),
            };
            Some(Ok(GraphCmd::Create {
                name: unquote(name),
                if_not_exists,
            }))
        }
        Some("DROP") if kind(1) == Some(false) => {
            let Some(name) = words.get(2) else {
                return Some(Err("DROP GRAPH needs a name".into()));
            };
            let rest: Vec<String> = words[3..].iter().map(|w| w.to_ascii_uppercase()).collect();
            let if_exists = match rest.as_slice() {
                [] => false,
                [a, b] if a == "IF" && b == "EXISTS" => true,
                _ => return Some(Err("expected DROP GRAPH <name> [IF EXISTS]".into())),
            };
            Some(Ok(GraphCmd::Drop {
                name: unquote(name),
                if_exists,
            }))
        }
        Some("SHOW") if kind(1) == Some(true) && words.len() == 2 => {
            Some(Ok(GraphCmd::Show { name: None }))
        }
        Some("SHOW") if kind(1) == Some(false) && words.len() == 3 => Some(Ok(GraphCmd::Show {
            name: Some(unquote(words[2])),
        })),
        Some("SHOW") if kind(1).is_some() => Some(Err("expected SHOW GRAPHS".into())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> GraphCmd {
        parse(s).unwrap().unwrap()
    }

    #[test]
    fn commands_parse_in_any_case_with_optional_clauses() {
        assert_eq!(
            ok("create graph Social;"),
            GraphCmd::Create {
                name: "Social".into(),
                if_not_exists: false
            }
        );
        assert_eq!(
            ok("CREATE DATABASE `my-g` if not exists"),
            GraphCmd::Create {
                name: "my-g".into(),
                if_not_exists: true
            }
        );
        assert_eq!(
            ok("DROP GRAPH g IF EXISTS"),
            GraphCmd::Drop {
                name: "g".into(),
                if_exists: true
            }
        );
        assert_eq!(
            ok("drop database g"),
            GraphCmd::Drop {
                name: "g".into(),
                if_exists: false
            }
        );
        assert_eq!(ok("SHOW GRAPHS"), GraphCmd::Show { name: None });
        assert_eq!(ok("show databases;"), GraphCmd::Show { name: None });
        assert_eq!(
            ok("SHOW GRAPH x"),
            GraphCmd::Show {
                name: Some("x".into())
            }
        );
    }

    #[test]
    fn cypher_is_not_mistaken_for_a_command() {
        for q in [
            "CREATE (n:Graph)",
            "CREATE INDEX FOR (n:A) ON (n.x)",
            "MATCH (n) RETURN n",
            "SHOW INDEXES",
            "SHOW CONSTRAINTS",
            "DROP INDEX x",
            "RETURN 'CREATE GRAPH x'",
        ] {
            assert!(parse(q).is_none(), "{q}");
        }
    }

    #[test]
    fn malformed_commands_are_errors() {
        for q in [
            "CREATE GRAPH",
            "DROP GRAPH",
            "CREATE GRAPH a IF",
            "DROP GRAPH a b",
            "SHOW GRAPHS x",
        ] {
            assert!(parse(q).unwrap().is_err(), "{q}");
        }
    }
}
