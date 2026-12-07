//! Statements above the query language: `EXPLAIN` / `PROFILE` prefixes and the schema commands
//! (`CREATE INDEX`, `CREATE CONSTRAINT`, `DROP INDEX`, `DROP CONSTRAINT`, `SHOW INDEXES`,
//! `SHOW CONSTRAINTS`).
//!
//! openCypher 9 has no schema commands, so [`parse`](crate::parse) does not know them and the
//! TCK-checked grammar is untouched. [`parse_statement`] is the entry point for an engine: it
//! recognizes these forms by their first keywords and hands everything else to
//! [`parse`](crate::parse). The syntax follows Neo4j 5 where an equivalent exists:
//!
//! ```text
//! [EXPLAIN | PROFILE] <query>
//! CREATE [RANGE | HASH] INDEX [name] [IF NOT EXISTS] FOR (n:Label) ON (n.p [, n.q ...])
//! CREATE CONSTRAINT [name] [IF NOT EXISTS] FOR (n:Label) REQUIRE n.p IS UNIQUE
//! CREATE CONSTRAINT [name] [IF NOT EXISTS] FOR (n:Label) REQUIRE (n.p, n.q) IS UNIQUE
//! CREATE CONSTRAINT [name] [IF NOT EXISTS] FOR (n:Label) REQUIRE n.p IS NOT NULL
//! DROP INDEX name [IF EXISTS]
//! DROP CONSTRAINT name [IF EXISTS]
//! SHOW INDEXES
//! SHOW CONSTRAINTS
//! ```
//!
//! `HASH` is a CactusDB extension (equality only). The `FOR ()-[r:TYPE]-() ...` form for
//! relationships parses, so an engine can answer with a precise "not supported yet".

use crate::ast::Query;
use crate::error::{ParseError, Span};
use crate::lexer::{Tok, Token, lex};
use crate::parser::parse;

/// One statement of the CactusDB dialect.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Statement {
    /// An ordinary query.
    Query(Query),
    /// `EXPLAIN query`: plan it, do not run it.
    Explain(Query),
    /// `PROFILE query`: run it and report what each operator did.
    Profile(Query),
    /// A schema command.
    Schema(SchemaCommand),
}

/// The kind of an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum IndexKind {
    /// Ordered: equality, range, prefix and ordered scans (the default).
    Range,
    /// Unordered: equality only, cheaper to maintain.
    Hash,
}

/// What a schema command applies to.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SchemaTarget {
    /// Nodes carrying a label.
    Node(String),
    /// Relationships of a type.
    Relationship(String),
}

/// The kind of a constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ConstraintKind {
    /// No two entities share the same (non-null) values of the properties.
    Unique,
    /// Every entity has a non-null value for the property.
    NotNull,
}

/// A schema command.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SchemaCommand {
    /// `CREATE INDEX`.
    CreateIndex {
        /// The explicit name, if one was given.
        name: Option<String>,
        /// Range or hash.
        kind: IndexKind,
        /// Label or relationship type.
        target: SchemaTarget,
        /// Indexed property keys, in order (more than one: a composite index).
        properties: Vec<String>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
        /// Where the command was written.
        span: Span,
    },
    /// `CREATE CONSTRAINT`.
    CreateConstraint {
        /// The explicit name, if one was given.
        name: Option<String>,
        /// Uniqueness or existence.
        kind: ConstraintKind,
        /// Label or relationship type.
        target: SchemaTarget,
        /// Constrained property keys.
        properties: Vec<String>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
        /// Where the command was written.
        span: Span,
    },
    /// `DROP INDEX name`.
    DropIndex {
        /// Index name.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `DROP CONSTRAINT name`.
    DropConstraint {
        /// Constraint name.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `SHOW INDEXES`.
    ShowIndexes,
    /// `SHOW CONSTRAINTS`.
    ShowConstraints,
}

/// Parses one statement: a query (optionally prefixed by `EXPLAIN` or `PROFILE`) or a schema
/// command. A single trailing `;` is tolerated.
pub fn parse_statement(source: &str) -> Result<Statement, ParseError> {
    let toks = lex(source)?;
    let first = toks.first();
    let Some(Token {
        tok: Tok::Word {
            text,
            quoted: false,
        },
        span,
    }) = first
    else {
        return parse(source).map(Statement::Query);
    };
    let word = text.to_ascii_uppercase();
    match word.as_str() {
        "EXPLAIN" | "PROFILE" => {
            // Blank the keyword with spaces so every span in the rest still points into
            // `source`.
            let mut rest = String::with_capacity(source.len());
            rest.push_str(&" ".repeat(span.end));
            rest.push_str(&source[span.end..]);
            let query = parse(&rest).map_err(|e| {
                if source[span.end..].trim().is_empty() {
                    ParseError::syntax(
                        format!("{word} must be followed by a query"),
                        Span::new(span.start, span.end),
                    )
                } else {
                    e
                }
            })?;
            Ok(if word == "EXPLAIN" {
                Statement::Explain(query)
            } else {
                Statement::Profile(query)
            })
        }
        "CREATE"
            if matches!(
                toks.get(1),
                Some(Token {
                    tok: Tok::Word { .. },
                    ..
                })
            ) =>
        {
            let mut p = Cursor { toks: &toks, i: 1 };
            p.create(*span).map(Statement::Schema)
        }
        "DROP" | "SHOW" => {
            let mut p = Cursor { toks: &toks, i: 1 };
            if word == "DROP" {
                p.drop_cmd().map(Statement::Schema)
            } else {
                p.show().map(Statement::Schema)
            }
        }
        _ => parse(source).map(Statement::Query),
    }
}

struct Cursor<'a> {
    toks: &'a [Token],
    i: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> &Token {
        self.toks.get(self.i).unwrap_or_else(|| {
            self.toks
                .last()
                .expect("the lexer always produces at least an end marker")
        })
    }

    fn span(&self) -> Span {
        self.peek().span
    }

    fn err(&self, what: &str) -> ParseError {
        ParseError::syntax(format!("expected {what}"), self.span())
    }

    fn bump(&mut self) {
        if self.i < self.toks.len() {
            self.i += 1;
        }
    }

    /// Consumes an unquoted keyword (case-insensitive).
    fn kw(&mut self, k: &str) -> bool {
        if let Tok::Word {
            text,
            quoted: false,
        } = &self.peek().tok
            && text.eq_ignore_ascii_case(k)
        {
            self.bump();
            return true;
        }
        false
    }

    fn at_kw(&self, k: &str) -> bool {
        matches!(&self.peek().tok, Tok::Word { text, quoted: false } if text.eq_ignore_ascii_case(k))
    }

    fn expect_kw(&mut self, k: &str) -> Result<(), ParseError> {
        if self.kw(k) {
            Ok(())
        } else {
            Err(self.err(&format!("`{k}`")))
        }
    }

    fn tok(&mut self, t: Tok, what: &str) -> Result<(), ParseError> {
        if self.peek().tok == t {
            self.bump();
            Ok(())
        } else {
            Err(self.err(what))
        }
    }

    fn name(&mut self, what: &str) -> Result<String, ParseError> {
        if let Tok::Word { text, .. } = &self.peek().tok {
            let t = text.clone();
            self.bump();
            Ok(t)
        } else {
            Err(self.err(what))
        }
    }

    fn end(&mut self) -> Result<(), ParseError> {
        if self.peek().tok == Tok::Semi {
            self.bump();
        }
        if self.peek().tok == Tok::Eof {
            Ok(())
        } else {
            Err(self.err("the end of the statement"))
        }
    }

    fn if_not_exists(&mut self) -> Result<bool, ParseError> {
        if self.kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            return Ok(true);
        }
        Ok(false)
    }

    fn optional_name(&mut self) -> Result<Option<String>, ParseError> {
        if self.at_kw("FOR") || self.at_kw("IF") {
            return Ok(None);
        }
        Ok(Some(self.name(
            "an index or constraint name, `IF NOT EXISTS` or `FOR`",
        )?))
    }

    /// `FOR (v:Label)` or `FOR ()-[v:TYPE]-()`. Returns the variable and the target.
    fn for_target(&mut self) -> Result<(String, SchemaTarget), ParseError> {
        self.expect_kw("FOR")?;
        self.tok(Tok::LParen, "`(`")?;
        if self.peek().tok == Tok::RParen {
            // ()-[r:TYPE]-()
            self.bump();
            self.tok(Tok::Minus, "`-`")?;
            self.tok(Tok::LBracket, "`[`")?;
            let var = self.name("a variable")?;
            self.tok(Tok::Colon, "`:`")?;
            let ty = self.name("a relationship type")?;
            self.tok(Tok::RBracket, "`]`")?;
            self.tok(Tok::Minus, "`-`")?;
            self.tok(Tok::LParen, "`(`")?;
            self.tok(Tok::RParen, "`)`")?;
            return Ok((var, SchemaTarget::Relationship(ty)));
        }
        let var = self.name("a variable")?;
        self.tok(Tok::Colon, "`:` and a label")?;
        let label = self.name("a label")?;
        self.tok(Tok::RParen, "`)`")?;
        Ok((var, SchemaTarget::Node(label)))
    }

    /// `var.prop`
    fn prop_ref(&mut self, var: &str) -> Result<String, ParseError> {
        let at = self.span();
        let v = self.name("the pattern variable")?;
        if v != var {
            return Err(ParseError::syntax(
                format!("`{v}` is not the pattern variable `{var}`"),
                at,
            ));
        }
        self.tok(Tok::Dot, "`.` and a property key")?;
        self.name("a property key")
    }

    /// `(var.a, var.b)` or, when `bare_ok`, a single `var.a`.
    fn prop_list(&mut self, var: &str, bare_ok: bool) -> Result<Vec<String>, ParseError> {
        if self.peek().tok == Tok::LParen {
            self.bump();
            let mut props = vec![self.prop_ref(var)?];
            while self.peek().tok == Tok::Comma {
                self.bump();
                props.push(self.prop_ref(var)?);
            }
            self.tok(Tok::RParen, "`)`")?;
            Ok(props)
        } else if bare_ok {
            Ok(vec![self.prop_ref(var)?])
        } else {
            Err(self.err("`(`"))
        }
    }

    fn create(&mut self, start: Span) -> Result<SchemaCommand, ParseError> {
        let mut kind = IndexKind::Range;
        let explicit = if self.kw("RANGE") {
            true
        } else if self.kw("HASH") {
            kind = IndexKind::Hash;
            true
        } else {
            false
        };
        if self.kw("INDEX") {
            let name = self.optional_name()?;
            let if_not_exists = self.if_not_exists()?;
            let (var, target) = self.for_target()?;
            self.expect_kw("ON")?;
            let properties = self.prop_list(&var, false)?;
            let span = start.to(self.span());
            self.end()?;
            return Ok(SchemaCommand::CreateIndex {
                name,
                kind,
                target,
                properties,
                if_not_exists,
                span,
            });
        }
        if explicit {
            return Err(self.err("`INDEX`"));
        }
        if self.kw("CONSTRAINT") {
            let name = self.optional_name()?;
            let if_not_exists = self.if_not_exists()?;
            let (var, target) = self.for_target()?;
            self.expect_kw("REQUIRE")?;
            let properties = self.prop_list(&var, true)?;
            self.expect_kw("IS")?;
            let kind = if self.kw("UNIQUE") {
                ConstraintKind::Unique
            } else if self.kw("NOT") {
                self.expect_kw("NULL")?;
                if properties.len() != 1 {
                    return Err(ParseError::syntax(
                        "an existence constraint covers exactly one property",
                        self.span(),
                    ));
                }
                ConstraintKind::NotNull
            } else {
                return Err(self.err("`UNIQUE` or `NOT NULL`"));
            };
            let span = start.to(self.span());
            self.end()?;
            return Ok(SchemaCommand::CreateConstraint {
                name,
                kind,
                target,
                properties,
                if_not_exists,
                span,
            });
        }
        Err(self.err("`INDEX`, `RANGE INDEX`, `HASH INDEX` or `CONSTRAINT`"))
    }

    fn drop_cmd(&mut self) -> Result<SchemaCommand, ParseError> {
        let is_index = if self.kw("INDEX") {
            true
        } else if self.kw("CONSTRAINT") {
            false
        } else {
            return Err(self.err("`INDEX` or `CONSTRAINT`"));
        };
        let name = self.name("a name")?;
        let mut if_exists = false;
        if self.kw("IF") {
            self.expect_kw("EXISTS")?;
            if_exists = true;
        }
        self.end()?;
        Ok(if is_index {
            SchemaCommand::DropIndex { name, if_exists }
        } else {
            SchemaCommand::DropConstraint { name, if_exists }
        })
    }

    fn show(&mut self) -> Result<SchemaCommand, ParseError> {
        let cmd = if self.kw("INDEXES") || self.kw("INDEX") {
            SchemaCommand::ShowIndexes
        } else if self.kw("CONSTRAINTS") || self.kw("CONSTRAINT") {
            SchemaCommand::ShowConstraints
        } else {
            return Err(self.err("`INDEXES` or `CONSTRAINTS`"));
        };
        self.end()?;
        Ok(cmd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(src: &str) -> SchemaCommand {
        match parse_statement(src).unwrap() {
            Statement::Schema(s) => s,
            other => panic!("not a schema command: {other:?}"),
        }
    }

    #[test]
    fn plain_queries_are_queries() {
        assert!(matches!(
            parse_statement("MATCH (n) RETURN n").unwrap(),
            Statement::Query(_)
        ));
        assert!(matches!(
            parse_statement("CREATE (n:Person)").unwrap(),
            Statement::Query(_)
        ));
        assert!(matches!(
            parse_statement("  // c\n RETURN 1;").unwrap(),
            Statement::Query(_)
        ));
    }

    #[test]
    fn explain_and_profile_keep_spans() {
        let src = "EXPLAIN MATCH (n) RETRN n";
        let err = parse_statement(src).unwrap_err();
        // The span points into the original text, past the blanked keyword.
        assert!(err.span.start >= "EXPLAIN ".len(), "{err:?}");
        assert!(matches!(
            parse_statement("explain MATCH (n) RETURN n").unwrap(),
            Statement::Explain(_)
        ));
        assert!(matches!(
            parse_statement("PROFILE MATCH (n) RETURN n").unwrap(),
            Statement::Profile(_)
        ));
        assert!(parse_statement("EXPLAIN").is_err());
    }

    #[test]
    fn create_index_forms() {
        match schema("CREATE INDEX FOR (n:Person) ON (n.name)") {
            SchemaCommand::CreateIndex {
                name,
                kind,
                target,
                properties,
                if_not_exists,
                ..
            } => {
                assert_eq!(name, None);
                assert_eq!(kind, IndexKind::Range);
                assert_eq!(target, SchemaTarget::Node("Person".into()));
                assert_eq!(properties, ["name"]);
                assert!(!if_not_exists);
            }
            other => panic!("{other:?}"),
        }
        match schema("CREATE HASH INDEX byid IF NOT EXISTS FOR (p:P) ON (p.a, p.b);") {
            SchemaCommand::CreateIndex {
                name,
                kind,
                properties,
                if_not_exists,
                ..
            } => {
                assert_eq!(name.as_deref(), Some("byid"));
                assert_eq!(kind, IndexKind::Hash);
                assert_eq!(properties, ["a", "b"]);
                assert!(if_not_exists);
            }
            other => panic!("{other:?}"),
        }
        match schema("CREATE INDEX r FOR ()-[t:TRANSFER]-() ON (t.amount)") {
            SchemaCommand::CreateIndex { target, .. } => {
                assert_eq!(target, SchemaTarget::Relationship("TRANSFER".into()));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn constraints_drop_show() {
        assert!(matches!(
            schema("CREATE CONSTRAINT FOR (n:U) REQUIRE n.id IS UNIQUE"),
            SchemaCommand::CreateConstraint {
                kind: ConstraintKind::Unique,
                ..
            }
        ));
        assert!(matches!(
            schema("CREATE CONSTRAINT c1 FOR (n:U) REQUIRE (n.a, n.b) IS UNIQUE"),
            SchemaCommand::CreateConstraint { properties, .. } if properties.len() == 2
        ));
        assert!(matches!(
            schema("CREATE CONSTRAINT FOR (n:U) REQUIRE n.id IS NOT NULL"),
            SchemaCommand::CreateConstraint {
                kind: ConstraintKind::NotNull,
                ..
            }
        ));
        assert_eq!(
            schema("DROP INDEX x IF EXISTS"),
            SchemaCommand::DropIndex {
                name: "x".into(),
                if_exists: true
            }
        );
        assert_eq!(schema("SHOW INDEXES"), SchemaCommand::ShowIndexes);
        assert_eq!(schema("show constraints;"), SchemaCommand::ShowConstraints);
    }

    #[test]
    fn mistakes_are_located() {
        for bad in [
            "CREATE INDEX FOR (n:P) ON n.name",
            "CREATE INDEX FOR (n:P) ON (m.name)",
            "CREATE CONSTRAINT FOR (n:P) REQUIRE n.a IS BANANA",
            "CREATE CONSTRAINT FOR (n:P) REQUIRE (n.a, n.b) IS NOT NULL",
            "DROP TABLE x",
            "SHOW STUFF",
            "CREATE INDEX FOR (n:P) ON (n.a) trailing",
        ] {
            assert!(parse_statement(bad).is_err(), "{bad}");
        }
    }
}
