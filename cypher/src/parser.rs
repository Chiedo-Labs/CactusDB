//! Hand-written recursive-descent parser with a precedence-climbing expression grammar.
//!
//! The parser accepts the openCypher 9 grammar plus the documented extensions (`=~`, existential
//! subqueries, chained comparisons). It never panics, recursion is bounded by [`MAX_NESTING`], and
//! the resulting expression trees are at most [`MAX_EXPR_DEPTH`] deep, so later passes (analysis,
//! printing, dropping) cannot overflow the stack on hostile input.

use crate::ast::*;
use crate::error::{ErrorClass, ParseError, Span, suggest};
use crate::lexer::{Tok, Token, lex};

/// Maximum syntactic nesting (parentheses, lists, calls, subqueries, prefix operators). A
/// stack budget applies on top, so unoptimized builds with large frames stop
/// earlier instead of overflowing.
pub const MAX_NESTING: usize = 64;
/// Maximum depth of a finished expression tree (long left-associative chains count).
pub const MAX_EXPR_DEPTH: usize = 600;
/// Maximum number of operands in one flat operator chain (`a + b + c + ...`). Chains build left-deep
/// trees without recursion, so they are capped while parsing rather than after.
const MAX_CHAIN: usize = 500;
/// Bytes of stack the parser may use for recursion before reporting "nested too deeply".
/// Unoptimized builds have much larger frames, so they get a larger budget; it must still
/// fit well inside a 2 MiB thread stack (Bolt connection threads, test threads).
#[cfg(debug_assertions)]
const PARSER_STACK_BUDGET: usize = 1280 * 1024; // 1.25 MiB
#[cfg(not(debug_assertions))]
const PARSER_STACK_BUDGET: usize = 768 * 1024;

/// Parses a statement: a query, a `UNION` of queries, or a standalone `CALL`.
///
/// A single trailing `;` is tolerated. Errors carry byte spans and an [`ErrorClass`]; use
/// [`ParseError::render`] for a caret-annotated message. Parsing checks grammar and clause
/// structure only; run [`crate::analyze`] for scoping, typing and aggregation rules.
pub fn parse(source: &str) -> Result<Query, ParseError> {
    let toks = lex(source)?;
    let mut p = Parser::new(toks);
    p.statement()
}

/// Parses a single expression, for example `n.age + 1 > $limit`.
pub fn parse_expression(source: &str) -> Result<Expr, ParseError> {
    let toks = lex(source)?;
    let mut p = Parser::new(toks);
    let e = p.expr()?;
    if *p.peek() != Tok::Eof {
        return Err(p.unexpected("the end of the expression"));
    }
    Ok(e)
}

/// Clause-start keywords, used for "did you mean" suggestions.
pub(crate) const CLAUSE_KEYWORDS: &[&str] = &[
    "MATCH", "OPTIONAL", "WITH", "UNWIND", "RETURN", "CREATE", "MERGE", "SET", "DELETE", "DETACH",
    "REMOVE", "CALL", "UNION", "WHERE", "ORDER", "SKIP", "LIMIT", "YIELD",
];

/// Words that cannot be used as an unquoted variable name.
const RESERVED: &[&str] = &[
    "ALL",
    "ASC",
    "ASCENDING",
    "BY",
    "CREATE",
    "DELETE",
    "DESC",
    "DESCENDING",
    "DETACH",
    "EXISTS",
    "LIMIT",
    "MATCH",
    "MERGE",
    "ON",
    "OPTIONAL",
    "ORDER",
    "REMOVE",
    "RETURN",
    "SET",
    "SKIP",
    "WHERE",
    "WITH",
    "UNION",
    "UNWIND",
    "AND",
    "AS",
    "CONTAINS",
    "DISTINCT",
    "ENDS",
    "IN",
    "IS",
    "NOT",
    "OR",
    "STARTS",
    "XOR",
    "FALSE",
    "TRUE",
    "NULL",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
];

fn is_reserved(w: &str) -> bool {
    RESERVED.iter().any(|r| w.eq_ignore_ascii_case(r))
}

struct Parser {
    toks: Vec<Token>,
    pos: usize,
    depth: usize,
    stack_base: usize,
}

type PResult<T> = Result<T, ParseError>;

/// Property map, `$param` and whether a map was written, of a node or relationship pattern.
type PatternProps = (Vec<(Ident, Expr)>, Option<Ident>, bool);

impl Parser {
    fn new(toks: Vec<Token>) -> Self {
        Self {
            toks,
            pos: 0,
            depth: 0,
            stack_base: crate::stack::here(),
        }
    }

    fn peek(&self) -> &Tok {
        &self.toks[self.pos].tok
    }

    fn peek_at(&self, n: usize) -> &Tok {
        let i = (self.pos + n).min(self.toks.len() - 1);
        &self.toks[i].tok
    }

    fn span(&self) -> Span {
        self.toks[self.pos].span
    }

    fn prev_span(&self) -> Span {
        self.toks[self.pos.saturating_sub(1)].span
    }

    fn since(&self, start: Span) -> Span {
        start.to(self.prev_span())
    }

    fn bump(&mut self) -> Token {
        let t = self.toks[self.pos].clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn describe(t: &Tok) -> String {
        match t {
            Tok::Word {
                text,
                quoted: false,
            } => format!("`{text}`"),
            Tok::Word { text, quoted: true } => format!("`{text}` (quoted)"),
            Tok::Int(i) => format!("`{i}`"),
            Tok::Float(x) => format!("`{x}`"),
            Tok::BadNumber => "a malformed number".into(),
            Tok::Str(_) => "a string literal".into(),
            Tok::Param(p) => format!("`${p}`"),
            Tok::Eof => "the end of the query".into(),
            Tok::LParen => "`(`".into(),
            Tok::RParen => "`)`".into(),
            Tok::LBracket => "`[`".into(),
            Tok::RBracket => "`]`".into(),
            Tok::LBrace => "`{`".into(),
            Tok::RBrace => "`}`".into(),
            Tok::Comma => "`,`".into(),
            Tok::Colon => "`:`".into(),
            Tok::Semi => "`;`".into(),
            Tok::Dot => "`.`".into(),
            Tok::DotDot => "`..`".into(),
            Tok::Pipe => "`|`".into(),
            Tok::Plus => "`+`".into(),
            Tok::PlusEq => "`+=`".into(),
            Tok::Minus => "`-`".into(),
            Tok::Star => "`*`".into(),
            Tok::Slash => "`/`".into(),
            Tok::Percent => "`%`".into(),
            Tok::Caret => "`^`".into(),
            Tok::Eq => "`=`".into(),
            Tok::RegexEq => "`=~`".into(),
            Tok::Ne => "`<>`".into(),
            Tok::Lt => "`<`".into(),
            Tok::Gt => "`>`".into(),
            Tok::Le => "`<=`".into(),
            Tok::Ge => "`>=`".into(),
        }
    }

    /// An "expected X, found Y" error at the current token, with context-aware help.
    fn unexpected(&self, expected: &str) -> ParseError {
        let mut err = ParseError::syntax(
            format!("expected {expected}, found {}", Self::describe(self.peek())),
            self.span(),
        );
        match self.peek() {
            Tok::Eq if self.pos > 0 && self.toks[self.pos - 1].tok == Tok::Eq => {
                err = err.with_help("equality is written `=`, not `==`");
            }
            Tok::Pipe if self.pos > 0 && self.toks[self.pos - 1].tok == Tok::Pipe => {
                err = err.with_help("`||` is not an operator; use `+` to concatenate strings");
            }
            Tok::Semi => {
                err = err.with_help("`;` is only allowed once, at the end of the statement");
            }
            Tok::Word {
                text,
                quoted: false,
            } => {
                if let Some(k) = suggest(text, CLAUSE_KEYWORDS.iter().copied()) {
                    err = err.with_help(format!("did you mean `{k}`?"));
                }
            }
            _ => {}
        }
        err
    }

    fn is_kw_at(&self, n: usize, kw: &str) -> bool {
        matches!(self.peek_at(n), Tok::Word { text, quoted: false } if text.eq_ignore_ascii_case(kw))
    }

    fn is_kw(&self, kw: &str) -> bool {
        self.is_kw_at(0, kw)
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> PResult<Span> {
        if self.is_kw(kw) {
            Ok(self.bump().span)
        } else {
            Err(self.unexpected(&format!("`{kw}`")))
        }
    }

    fn eat(&mut self, t: &Tok) -> bool {
        if self.peek() == t {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, t: &Tok) -> PResult<Span> {
        if self.peek() == t {
            Ok(self.bump().span)
        } else {
            Err(self.unexpected(&Self::describe(t)))
        }
    }

    /// Whether token `pos+n` ends exactly where token `pos+n+1` starts.
    fn adjacent(&self, n: usize) -> bool {
        let a = (self.pos + n).min(self.toks.len() - 1);
        let b = (self.pos + n + 1).min(self.toks.len() - 1);
        self.toks[a].span.end == self.toks[b].span.start
    }

    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> PResult<T>) -> PResult<T> {
        self.depth += 1;
        if self.depth > MAX_NESTING || crate::stack::used(self.stack_base) > PARSER_STACK_BUDGET {
            return Err(
                ParseError::syntax("the query is nested too deeply", self.span()).with_help(
                    format!("at most {MAX_NESTING} levels of nesting are supported"),
                ),
            );
        }
        let r = f(self);
        self.depth -= 1;
        r
    }

    /// Any word, quoted or not, including reserved words: labels, types, property keys.
    fn schema_name(&mut self, what: &str) -> PResult<Ident> {
        match self.peek().clone() {
            Tok::Word { text, .. } => {
                let span = self.bump().span;
                Ok(Ident { name: text, span })
            }
            _ => Err(self.unexpected(what)),
        }
    }

    /// A variable name: not a reserved word unless quoted.
    fn variable(&mut self, what: &str) -> PResult<Ident> {
        match self.peek().clone() {
            Tok::Word { text, quoted } => {
                if !quoted && is_reserved(&text) {
                    return Err(ParseError::syntax(
                        format!("expected {what}, found the reserved word `{text}`"),
                        self.span(),
                    )
                    .with_help(format!(
                        "quote it with backquotes to use it as a name: `{text}`"
                    )));
                }
                let span = self.bump().span;
                Ok(Ident { name: text, span })
            }
            _ => Err(self.unexpected(what)),
        }
    }

    fn statement(&mut self) -> PResult<Query> {
        let start = self.span();
        let clauses = self.clauses()?;
        self.expect_clause_boundary()?;
        validate_clauses(&clauses, start, Ctx::Top)?;
        let mut unions = Vec::new();
        while self.is_kw("UNION") {
            let kw = self.bump().span;
            let all = self.eat_kw("ALL");
            let part_start = self.span();
            let clauses = self.clauses()?;
            self.expect_clause_boundary()?;
            validate_clauses(&clauses, part_start, Ctx::Top)?;
            unions.push(UnionPart {
                all,
                clauses,
                span: kw.to(self.prev_span()),
            });
        }
        let had_semi = self.eat(&Tok::Semi);
        if *self.peek() != Tok::Eof {
            let e = self.unexpected("a clause or the end of the query");
            return Err(if had_semi {
                e.with_help("only one statement can be run at a time; `;` may only end it")
            } else {
                e
            });
        }
        Ok(Query {
            clauses,
            unions,
            span: start.to(self.prev_span()),
        })
    }

    /// After the clauses of a query part only `UNION`, `;` or the end may follow. Checked before
    /// structural validation so that a typo such as `WHRE` is reported as the typo it is.
    fn expect_clause_boundary(&self) -> PResult<()> {
        if matches!(self.peek(), Tok::Eof | Tok::Semi) || self.is_kw("UNION") {
            Ok(())
        } else {
            Err(self.unexpected("a clause keyword or the end of the query"))
        }
    }

    /// Parses clauses until something that cannot start a clause.
    fn clauses(&mut self) -> PResult<Vec<Clause>> {
        let mut out = Vec::new();
        while let Some(c) = self.next_clause()? {
            out.push(c);
        }
        Ok(out)
    }

    /// The next clause, or `None` if the next token cannot start one.
    fn next_clause(&mut self) -> PResult<Option<Clause>> {
        {
            let c = match self.peek() {
                Tok::Word {
                    text,
                    quoted: false,
                } => match text.to_ascii_uppercase().as_str() {
                    "MATCH" => Clause::Match(self.match_clause(false)?),
                    "OPTIONAL" => {
                        let start = self.bump().span;
                        if !self.is_kw("MATCH") {
                            return Err(self.unexpected("`MATCH` after `OPTIONAL`"));
                        }
                        let mut m = self.match_clause(true)?;
                        m.span = start.to(m.span);
                        Clause::Match(m)
                    }
                    "UNWIND" => Clause::Unwind(self.unwind_clause()?),
                    "CREATE" => Clause::Create(self.create_clause()?),
                    "MERGE" => Clause::Merge(self.merge_clause()?),
                    "SET" => Clause::Set(self.set_clause()?),
                    "REMOVE" => Clause::Remove(self.remove_clause()?),
                    "DELETE" | "DETACH" => Clause::Delete(self.delete_clause()?),
                    "WITH" => Clause::With(self.with_clause()?),
                    "RETURN" => Clause::Return(self.return_clause()?),
                    "CALL" => Clause::Call(self.call_clause()?),
                    "FOREACH" | "LOAD" | "USING" | "FINISH" | "OFFSET" | "FILTER" | "LET"
                    | "FOR" | "NEXT" | "INSERT" => {
                        return Err(ParseError::unsupported(
                            format!("`{}` is not part of openCypher 9", text.to_uppercase()),
                            self.span(),
                        ));
                    }
                    _ => return Ok(None),
                },
                _ => return Ok(None),
            };
            Ok(Some(c))
        }
    }

    fn match_clause(&mut self, optional: bool) -> PResult<MatchClause> {
        let start = self.expect_kw("MATCH")?;
        let pattern = self.pattern()?;
        let where_clause = self.opt_where()?;
        Ok(MatchClause {
            optional,
            pattern,
            where_clause,
            span: self.since(start),
        })
    }

    fn opt_where(&mut self) -> PResult<Option<Expr>> {
        if self.eat_kw("WHERE") {
            Ok(Some(self.expr()?))
        } else {
            Ok(None)
        }
    }

    fn unwind_clause(&mut self) -> PResult<UnwindClause> {
        let start = self.expect_kw("UNWIND")?;
        let expr = self.expr()?;
        self.expect_kw("AS")?;
        let variable = self.variable("a variable name after `AS`")?;
        Ok(UnwindClause {
            expr,
            variable,
            span: self.since(start),
        })
    }

    fn create_clause(&mut self) -> PResult<CreateClause> {
        let start = self.expect_kw("CREATE")?;
        let pattern = self.pattern()?;
        Ok(CreateClause {
            pattern,
            span: self.since(start),
        })
    }

    fn merge_clause(&mut self) -> PResult<MergeClause> {
        let start = self.expect_kw("MERGE")?;
        let pattern = self.pattern_part()?;
        let mut actions = Vec::new();
        while self.is_kw("ON") {
            let on = self.bump().span;
            let on_match = if self.eat_kw("MATCH") {
                true
            } else if self.eat_kw("CREATE") {
                false
            } else {
                return Err(self.unexpected("`MATCH` or `CREATE` after `ON`"));
            };
            self.expect_kw("SET")?;
            let items = self.set_items()?;
            actions.push(MergeAction {
                on_match,
                items,
                span: self.since(on),
            });
        }
        Ok(MergeClause {
            pattern,
            actions,
            span: self.since(start),
        })
    }

    fn set_clause(&mut self) -> PResult<SetClause> {
        let start = self.expect_kw("SET")?;
        let items = self.set_items()?;
        Ok(SetClause {
            items,
            span: self.since(start),
        })
    }

    fn set_items(&mut self) -> PResult<Vec<SetItem>> {
        let mut items = vec![self.set_item()?];
        while self.eat(&Tok::Comma) {
            items.push(self.set_item()?);
        }
        Ok(items)
    }

    fn set_item(&mut self) -> PResult<SetItem> {
        let target = self.property_expression()?;
        match (&target.kind, self.peek()) {
            (ExprKind::Variable(name), Tok::Colon) => {
                let variable = Ident {
                    name: name.clone(),
                    span: target.span,
                };
                let labels = self.labels()?;
                Ok(SetItem::Labels { variable, labels })
            }
            (ExprKind::Variable(name), Tok::Eq | Tok::PlusEq) => {
                let variable = Ident {
                    name: name.clone(),
                    span: target.span,
                };
                let add = *self.peek() == Tok::PlusEq;
                self.bump();
                let value = self.expr()?;
                Ok(SetItem::Map {
                    variable,
                    add,
                    value,
                })
            }
            (ExprKind::Property(..), Tok::Eq) => {
                self.bump();
                let value = self.expr()?;
                Ok(SetItem::Property { target, value })
            }
            (ExprKind::Variable(_), _) => {
                Err(self.unexpected("`=`, `+=` or `:Label` after the variable in `SET`"))
            }
            _ => Err(self.unexpected("`=` after the property in `SET`")),
        }
    }

    fn remove_clause(&mut self) -> PResult<RemoveClause> {
        let start = self.expect_kw("REMOVE")?;
        let mut items = Vec::new();
        loop {
            let target = self.property_expression()?;
            match (&target.kind, self.peek()) {
                (ExprKind::Variable(name), Tok::Colon) => {
                    let variable = Ident {
                        name: name.clone(),
                        span: target.span,
                    };
                    let labels = self.labels()?;
                    items.push(RemoveItem::Labels { variable, labels });
                }
                (ExprKind::Property(..), _) => items.push(RemoveItem::Property(target)),
                _ => return Err(self.unexpected("`:Label` or a property access in `REMOVE`")),
            }
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        Ok(RemoveClause {
            items,
            span: self.since(start),
        })
    }

    fn delete_clause(&mut self) -> PResult<DeleteClause> {
        let start = self.span();
        let detach = self.eat_kw("DETACH");
        self.expect_kw("DELETE")?;
        let mut exprs = vec![self.expr()?];
        while self.eat(&Tok::Comma) {
            exprs.push(self.expr()?);
        }
        Ok(DeleteClause {
            detach,
            exprs,
            span: self.since(start),
        })
    }

    fn with_clause(&mut self) -> PResult<WithClause> {
        let start = self.expect_kw("WITH")?;
        let p = self.projection()?;
        let where_clause = self.opt_where()?;
        Ok(WithClause {
            distinct: p.distinct,
            star: p.star,
            items: p.items,
            order_by: p.order_by,
            skip: p.skip,
            limit: p.limit,
            where_clause,
            span: self.since(start),
        })
    }

    fn return_clause(&mut self) -> PResult<ReturnClause> {
        let start = self.expect_kw("RETURN")?;
        let p = self.projection()?;
        Ok(ReturnClause {
            distinct: p.distinct,
            star: p.star,
            items: p.items,
            order_by: p.order_by,
            skip: p.skip,
            limit: p.limit,
            span: self.since(start),
        })
    }

    fn projection(&mut self) -> PResult<Projection> {
        let distinct = self.eat_kw("DISTINCT");
        let mut star = false;
        let mut items = Vec::new();
        if *self.peek() == Tok::Star {
            self.bump();
            star = true;
            while self.eat(&Tok::Comma) {
                items.push(self.return_item()?);
            }
        } else {
            loop {
                items.push(self.return_item()?);
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
        }
        let mut order_by = Vec::new();
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let expr = self.expr()?;
                let descending = if self.eat_kw("DESC") || self.eat_kw("DESCENDING") {
                    true
                } else {
                    let _ = self.eat_kw("ASC") || self.eat_kw("ASCENDING");
                    false
                };
                order_by.push(SortItem { expr, descending });
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
        }
        let skip = if self.eat_kw("SKIP") {
            Some(self.expr()?)
        } else {
            None
        };
        let limit = if self.eat_kw("LIMIT") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Projection {
            distinct,
            star,
            items,
            order_by,
            skip,
            limit,
        })
    }

    fn return_item(&mut self) -> PResult<ReturnItem> {
        let expr = self.expr()?;
        let mut span = expr.span;
        let alias = if self.eat_kw("AS") {
            let id = self.variable("an alias after `AS`")?;
            span = span.to(id.span);
            Some(id)
        } else {
            None
        };
        Ok(ReturnItem { expr, alias, span })
    }

    fn call_clause(&mut self) -> PResult<CallClause> {
        let start = self.expect_kw("CALL")?;
        let name_start = self.span();
        let mut procedure = self.schema_name("a procedure name")?.name;
        while *self.peek() == Tok::Dot {
            self.bump();
            procedure.push('.');
            procedure.push_str(&self.schema_name("a procedure name part after `.`")?.name);
        }
        let name_span = self.since(name_start);
        let args = if self.eat(&Tok::LParen) {
            let mut args = Vec::new();
            if *self.peek() != Tok::RParen {
                loop {
                    args.push(self.expr()?);
                    if !self.eat(&Tok::Comma) {
                        break;
                    }
                }
            }
            self.expect(&Tok::RParen)?;
            Some(args)
        } else {
            None
        };
        let yield_clause = if self.is_kw("YIELD") {
            let ystart = self.bump().span;
            let mut star = false;
            let mut items = Vec::new();
            if self.eat(&Tok::Star) {
                star = true;
            } else {
                loop {
                    let field = self.schema_name("a procedure result field")?;
                    let alias = if self.eat_kw("AS") {
                        Some(self.variable("a variable name after `AS`")?)
                    } else {
                        None
                    };
                    items.push(YieldItem { field, alias });
                    if !self.eat(&Tok::Comma) {
                        break;
                    }
                }
            }
            let where_clause = self.opt_where()?;
            Some(YieldClause {
                star,
                items,
                where_clause,
                span: self.since(ystart),
            })
        } else {
            None
        };
        Ok(CallClause {
            procedure,
            name_span,
            args,
            yield_clause,
            span: self.since(start),
        })
    }

    fn pattern(&mut self) -> PResult<Pattern> {
        let start = self.span();
        let mut parts = vec![self.pattern_part()?];
        while self.eat(&Tok::Comma) {
            parts.push(self.pattern_part()?);
        }
        Ok(Pattern {
            parts,
            span: self.since(start),
        })
    }

    fn pattern_part(&mut self) -> PResult<PatternPart> {
        let start = self.span();
        let mut variable = None;
        if matches!(self.peek(), Tok::Word { .. }) && *self.peek_at(1) == Tok::Eq {
            variable = Some(self.variable("a path variable")?);
            self.bump();
        }
        let mode = if self.is_kw("shortestPath") && *self.peek_at(1) == Tok::LParen {
            Some(PathMode::Shortest)
        } else if self.is_kw("allShortestPaths") && *self.peek_at(1) == Tok::LParen {
            Some(PathMode::AllShortest)
        } else {
            None
        };
        if mode.is_some() {
            self.bump();
            self.bump();
        }
        let mut part = self.pattern_chain()?;
        if mode.is_some() {
            self.expect(&Tok::RParen)?;
        }
        part.variable = variable;
        part.mode = mode;
        part.span = self.since(start);
        Ok(part)
    }

    fn pattern_chain(&mut self) -> PResult<PatternPart> {
        let start = self.span();
        let first = self.node_pattern()?;
        let mut steps = Vec::new();
        while matches!(self.peek(), Tok::Minus | Tok::Lt) {
            let rel = self.rel_pattern()?;
            let node = self.node_pattern()?;
            steps.push((rel, node));
        }
        Ok(PatternPart {
            variable: None,
            mode: None,
            start: first,
            steps,
            span: self.since(start),
        })
    }

    fn labels(&mut self) -> PResult<Vec<Ident>> {
        let mut labels = Vec::new();
        while self.eat(&Tok::Colon) {
            labels.push(self.schema_name("a label name")?);
        }
        Ok(labels)
    }

    fn node_pattern(&mut self) -> PResult<NodePattern> {
        let start = self.expect(&Tok::LParen)?;
        let variable = if matches!(self.peek(), Tok::Word { .. }) {
            Some(self.variable("a variable name")?)
        } else {
            None
        };
        let labels = self.labels()?;
        let (properties, param_properties, has_properties) = self.pattern_properties()?;
        let end = self.expect(&Tok::RParen)?;
        Ok(NodePattern {
            variable,
            labels,
            properties,
            param_properties,
            has_properties,
            span: start.to(end),
        })
    }

    fn pattern_properties(&mut self) -> PResult<PatternProps> {
        match self.peek().clone() {
            Tok::LBrace => Ok((self.map_entries()?, None, true)),
            Tok::Param(name) => {
                let span = self.bump().span;
                Ok((Vec::new(), Some(Ident { name, span }), false))
            }
            _ => Ok((Vec::new(), None, false)),
        }
    }

    fn rel_pattern(&mut self) -> PResult<RelPattern> {
        let start = self.span();
        let left_arrow = if *self.peek() == Tok::Lt {
            if !(*self.peek_at(1) == Tok::Minus && self.adjacent(0)) {
                return Err(self.unexpected("`<-` in a relationship pattern"));
            }
            self.bump();
            self.bump();
            true
        } else {
            self.expect(&Tok::Minus)?;
            false
        };
        let mut variable = None;
        let mut types = Vec::new();
        let mut length = None;
        let mut properties = Vec::new();
        let mut param_properties = None;
        let mut has_properties = false;
        let has_detail = self.eat(&Tok::LBracket);
        if has_detail {
            if matches!(self.peek(), Tok::Word { .. }) {
                variable = Some(self.variable("a variable name")?);
            }
            if self.eat(&Tok::Colon) {
                types.push(self.schema_name("a relationship type")?);
                while self.eat(&Tok::Pipe) {
                    self.eat(&Tok::Colon);
                    types.push(self.schema_name("a relationship type")?);
                }
            }
            if *self.peek() == Tok::Star {
                length = Some(self.range_length()?);
            } else if *self.peek() == Tok::DotDot {
                return Err(ParseError::syntax_class(
                    ErrorClass::InvalidRelationshipPattern,
                    "a range needs a leading `*`",
                    self.span(),
                )
                .with_help("variable-length relationships are written `[:TYPE*1..3]`"));
            }
            (properties, param_properties, has_properties) = self.pattern_properties()?;
            self.expect(&Tok::RBracket)?;
        }
        let mut end = self.expect(&Tok::Minus)?;
        let right_arrow = if *self.peek() == Tok::Gt && self.toks[self.pos].span.start == end.end {
            end = self.bump().span;
            true
        } else {
            false
        };
        let direction = match (left_arrow, right_arrow) {
            (false, true) => Direction::Outgoing,
            (true, false) => Direction::Incoming,
            (false, false) => Direction::Undirected,
            (true, true) => Direction::Both,
        };
        Ok(RelPattern {
            variable,
            types,
            length,
            properties,
            param_properties,
            has_properties,
            direction,
            has_detail,
            span: start.to(end),
        })
    }

    fn range_length(&mut self) -> PResult<RangeLength> {
        let star = self.expect(&Tok::Star)?;
        let mut min = None;
        let mut max = None;
        let mut exact = false;
        let bound = |p: &mut Self| -> PResult<Option<u64>> {
            match p.peek() {
                Tok::Int(n) => {
                    let n = *n;
                    p.bump();
                    Ok(Some(n))
                }
                Tok::Minus => Err(ParseError::syntax_class(
                    ErrorClass::InvalidRelationshipPattern,
                    "range bounds cannot be negative",
                    p.span(),
                )),
                _ => Ok(None),
            }
        };
        min = bound(self)?.or(min);
        if self.eat(&Tok::DotDot) {
            max = bound(self)?;
        } else if min.is_some() {
            max = min;
            exact = true;
        }
        Ok(RangeLength {
            min,
            max,
            exact,
            span: self.since(star),
        })
    }

    fn map_entries(&mut self) -> PResult<Vec<(Ident, Expr)>> {
        self.expect(&Tok::LBrace)?;
        let mut out = Vec::new();
        if !self.eat(&Tok::RBrace) {
            loop {
                let key = self.schema_name("a property name")?;
                self.expect(&Tok::Colon)?;
                out.push((key, self.expr()?));
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
            self.expect(&Tok::RBrace)?;
        }
        Ok(out)
    }

    fn expr(&mut self) -> PResult<Expr> {
        let e = self.nested(|p| p.or_expr())?;
        check_depth(&e)?;
        Ok(e)
    }

    fn chain_guard(&self, n: usize) -> PResult<()> {
        if n > MAX_CHAIN {
            return Err(ParseError::syntax(
                "this operator chain is too long",
                self.span(),
            )
            .with_help(format!(
                "at most {MAX_CHAIN} operands per chain are supported; split it with parentheses or use a list"
            )));
        }
        Ok(())
    }

    fn binary(op: BinaryOp, a: Expr, b: Expr) -> Expr {
        let span = a.span.to(b.span);
        Expr {
            kind: ExprKind::Binary(op, Box::new(a), Box::new(b)),
            span,
        }
    }

    fn or_expr(&mut self) -> PResult<Expr> {
        let left = self.xor_expr()?;
        if !self.is_kw("OR") {
            return Ok(left);
        }
        self.or_expr_rest(left)
    }

    fn or_expr_rest(&mut self, mut left: Expr) -> PResult<Expr> {
        let mut n = 0;
        while self.eat_kw("OR") {
            n += 1;
            self.chain_guard(n)?;
            let right = self.xor_expr()?;
            left = Self::binary(BinaryOp::Or, left, right);
        }
        Ok(left)
    }

    fn xor_expr(&mut self) -> PResult<Expr> {
        let left = self.and_expr()?;
        if !self.is_kw("XOR") {
            return Ok(left);
        }
        self.xor_expr_rest(left)
    }

    fn xor_expr_rest(&mut self, mut left: Expr) -> PResult<Expr> {
        let mut n = 0;
        while self.eat_kw("XOR") {
            n += 1;
            self.chain_guard(n)?;
            let right = self.and_expr()?;
            left = Self::binary(BinaryOp::Xor, left, right);
        }
        Ok(left)
    }

    fn and_expr(&mut self) -> PResult<Expr> {
        let left = self.not_expr()?;
        if !self.is_kw("AND") {
            return Ok(left);
        }
        self.and_expr_rest(left)
    }

    fn and_expr_rest(&mut self, mut left: Expr) -> PResult<Expr> {
        let mut n = 0;
        while self.eat_kw("AND") {
            n += 1;
            self.chain_guard(n)?;
            let right = self.not_expr()?;
            left = Self::binary(BinaryOp::And, left, right);
        }
        Ok(left)
    }

    fn not_expr(&mut self) -> PResult<Expr> {
        if self.is_kw("NOT") {
            return self.not_rest();
        }
        self.comparison()
    }

    fn not_rest(&mut self) -> PResult<Expr> {
        let start = self.bump().span;
        let e = self.nested(|p| p.not_expr())?;
        let span = start.to(e.span);
        Ok(Expr {
            kind: ExprKind::Unary(UnaryOp::Not, Box::new(e)),
            span,
        })
    }

    /// Collapses pending comparison operands into one expression.
    fn fold_chain(mut operands: Vec<Expr>, ops: Vec<BinaryOp>) -> Expr {
        if ops.len() == 1 {
            let b = operands.pop().expect("two operands");
            let a = operands.pop().expect("two operands");
            return Self::binary(ops[0], a, b);
        }
        let span = operands[0].span.to(operands[operands.len() - 1].span);
        Expr {
            kind: ExprKind::Chain { operands, ops },
            span,
        }
    }

    /// Comparison chain (`a < b <= c`) over predicate-level operands. The string, list, regex and
    /// null predicates (`IN`, `STARTS WITH`, `ENDS WITH`, `CONTAINS`, `=~`, `IS [NOT] NULL`) bind
    /// *tighter* than the comparison operators, so `a = b IS NULL` is `a = (b IS NULL)`.
    fn comparison(&mut self) -> PResult<Expr> {
        let first = self.predicate()?;
        if !matches!(
            self.peek(),
            Tok::Eq | Tok::Ne | Tok::Lt | Tok::Le | Tok::Gt | Tok::Ge
        ) {
            return Ok(first);
        }
        self.comparison_rest(first)
    }

    fn comparison_rest(&mut self, first: Expr) -> PResult<Expr> {
        let mut operands = vec![first];
        let mut ops: Vec<BinaryOp> = Vec::new();
        let mut steps = 0;
        loop {
            steps += 1;
            self.chain_guard(steps)?;
            let rel_op = match self.peek() {
                Tok::Eq => Some(BinaryOp::Eq),
                Tok::Ne => Some(BinaryOp::Ne),
                Tok::Lt => Some(BinaryOp::Lt),
                Tok::Le => Some(BinaryOp::Le),
                Tok::Gt => Some(BinaryOp::Gt),
                Tok::Ge => Some(BinaryOp::Ge),
                _ => None,
            };
            let Some(op) = rel_op else { break };
            self.bump();
            let right = self.predicate()?;
            ops.push(op);
            operands.push(right);
        }
        if ops.is_empty() {
            Ok(operands.pop().expect("one operand"))
        } else {
            Ok(Self::fold_chain(operands, ops))
        }
    }

    /// Predicate level: left-associative `IN`, `STARTS WITH`, `ENDS WITH`, `CONTAINS`, `=~` and
    /// `IS [NOT] NULL` over additive operands.
    fn predicate(&mut self) -> PResult<Expr> {
        let mut left = self.additive()?;
        let mut steps = 0;
        loop {
            steps += 1;
            self.chain_guard(steps)?;
            let kind = if self.is_kw("IN") {
                Some((BinaryOp::In, 1))
            } else if self.is_kw("STARTS") && self.is_kw_at(1, "WITH") {
                Some((BinaryOp::StartsWith, 2))
            } else if self.is_kw("ENDS") && self.is_kw_at(1, "WITH") {
                Some((BinaryOp::EndsWith, 2))
            } else if self.is_kw("CONTAINS") {
                Some((BinaryOp::Contains, 1))
            } else if *self.peek() == Tok::RegexEq {
                Some((BinaryOp::RegexMatch, 1))
            } else {
                None
            };
            if let Some((op, words)) = kind {
                for _ in 0..words {
                    self.bump();
                }
                let right = self.additive()?;
                left = Self::binary(op, left, right);
            } else if self.is_kw("IS") {
                self.bump();
                let negated = self.eat_kw("NOT");
                let end = self.expect_kw("NULL")?;
                let span = left.span.to(end);
                left = Expr {
                    kind: ExprKind::IsNull {
                        expr: Box::new(left),
                        negated,
                    },
                    span,
                };
            } else {
                return Ok(left);
            }
        }
    }

    fn additive(&mut self) -> PResult<Expr> {
        let left = self.multiplicative()?;
        if !matches!(self.peek(), Tok::Plus | Tok::Minus) {
            return Ok(left);
        }
        self.additive_rest(left)
    }

    fn additive_rest(&mut self, mut left: Expr) -> PResult<Expr> {
        let mut n = 0;
        loop {
            let op = match self.peek() {
                Tok::Plus => BinaryOp::Add,
                Tok::Minus => BinaryOp::Sub,
                _ => return Ok(left),
            };
            n += 1;
            self.chain_guard(n)?;
            self.bump();
            let right = self.multiplicative()?;
            left = Self::binary(op, left, right);
        }
    }

    fn multiplicative(&mut self) -> PResult<Expr> {
        let left = self.power()?;
        if !matches!(self.peek(), Tok::Star | Tok::Slash | Tok::Percent) {
            return Ok(left);
        }
        self.multiplicative_rest(left)
    }

    fn multiplicative_rest(&mut self, mut left: Expr) -> PResult<Expr> {
        let mut n = 0;
        loop {
            let op = match self.peek() {
                Tok::Star => BinaryOp::Mul,
                Tok::Slash => BinaryOp::Div,
                Tok::Percent => BinaryOp::Mod,
                _ => return Ok(left),
            };
            n += 1;
            self.chain_guard(n)?;
            self.bump();
            let right = self.power()?;
            left = Self::binary(op, left, right);
        }
    }

    fn power(&mut self) -> PResult<Expr> {
        let left = self.unary()?;
        if *self.peek() != Tok::Caret {
            return Ok(left);
        }
        self.power_rest(left)
    }

    fn power_rest(&mut self, mut left: Expr) -> PResult<Expr> {
        let mut n = 0;
        while self.eat(&Tok::Caret) {
            n += 1;
            self.chain_guard(n)?;
            let right = self.unary()?;
            left = Self::binary(BinaryOp::Pow, left, right);
        }
        Ok(left)
    }

    fn unary(&mut self) -> PResult<Expr> {
        let op = match self.peek() {
            Tok::Minus => UnaryOp::Neg,
            Tok::Plus => UnaryOp::Pos,
            _ => return self.postfix(),
        };
        self.unary_rest(op)
    }

    fn unary_rest(&mut self, op: UnaryOp) -> PResult<Expr> {
        let start = self.bump().span;
        // `-9223372036854775808` is only representable as a negated literal.
        if op == UnaryOp::Neg
            && let Tok::Int(n) = *self.peek()
            && n == i64::MIN.unsigned_abs()
        {
            let end = self.bump().span;
            return Ok(Expr {
                kind: ExprKind::Literal(Literal::Int(i64::MIN)),
                span: start.to(end),
            });
        }
        let e = self.nested(|p| p.unary())?;
        let span = start.to(e.span);
        Ok(Expr {
            kind: ExprKind::Unary(op, Box::new(e)),
            span,
        })
    }

    /// `Atom { .key | [index] | [a..b] } [:Label]*`
    fn postfix(&mut self) -> PResult<Expr> {
        let e = self.atom()?;
        if !matches!(self.peek(), Tok::Dot | Tok::LBracket | Tok::Colon) {
            return Ok(e);
        }
        self.postfix_rest(e)
    }

    fn postfix_rest(&mut self, mut e: Expr) -> PResult<Expr> {
        let mut n = 0;
        loop {
            n += 1;
            self.chain_guard(n)?;
            match self.peek() {
                Tok::Dot => {
                    self.bump();
                    let key = self.schema_name("a property name after `.`")?;
                    let span = e.span.to(key.span);
                    e = Expr {
                        kind: ExprKind::Property(Box::new(e), key),
                        span,
                    };
                }
                Tok::LBracket => {
                    self.bump();
                    e = self.subscript(e)?;
                }
                _ => break,
            }
        }
        if *self.peek() == Tok::Colon {
            let labels = self.labels()?;
            let span = self.since(e.span);
            e = Expr {
                kind: ExprKind::HasLabels(Box::new(e), labels),
                span,
            };
        }
        Ok(e)
    }

    /// After `[`: `index]`, `from..to]`, `..to]`, `from..]`.
    fn subscript(&mut self, base: Expr) -> PResult<Expr> {
        let from = if matches!(self.peek(), Tok::DotDot) {
            None
        } else {
            Some(Box::new(self.expr()?))
        };
        if self.eat(&Tok::DotDot) {
            let to = if *self.peek() == Tok::RBracket {
                None
            } else {
                Some(Box::new(self.expr()?))
            };
            let end = self.expect(&Tok::RBracket)?;
            let span = base.span.to(end);
            return Ok(Expr {
                kind: ExprKind::Slice {
                    expr: Box::new(base),
                    from,
                    to,
                },
                span,
            });
        }
        let end = self.expect(&Tok::RBracket)?;
        let span = base.span.to(end);
        Ok(Expr {
            kind: ExprKind::Index(
                Box::new(base),
                from.ok_or_else(|| self.unexpected("an index expression"))?,
            ),
            span,
        })
    }

    /// `Atom { .key }`: the left-hand side of `SET a.b = ...`.
    fn property_expression(&mut self) -> PResult<Expr> {
        let mut e = self.atom()?;
        let mut n = 0;
        while *self.peek() == Tok::Dot {
            n += 1;
            self.chain_guard(n)?;
            self.bump();
            let key = self.schema_name("a property name after `.`")?;
            let span = e.span.to(key.span);
            e = Expr {
                kind: ExprKind::Property(Box::new(e), key),
                span,
            };
        }
        Ok(e)
    }

    fn lit(&self, l: Literal, span: Span) -> Expr {
        Expr {
            kind: ExprKind::Literal(l),
            span,
        }
    }

    fn atom(&mut self) -> PResult<Expr> {
        match self.peek() {
            Tok::LParen => self.paren_or_pattern(),
            Tok::LBracket => self.bracket_expr(),
            Tok::LBrace => self.map_atom(),
            Tok::Word { .. } => {
                let span = self.span();
                self.word_atom(span)
            }
            _ => self.scalar_atom(),
        }
    }

    fn map_atom(&mut self) -> PResult<Expr> {
        let span = self.span();
        let entries = self.map_entries()?;
        Ok(Expr {
            kind: ExprKind::Map(entries),
            span: self.since(span),
        })
    }

    /// Literals and parameters.
    fn scalar_atom(&mut self) -> PResult<Expr> {
        let tok = self.peek().clone();
        let span = self.span();
        match tok {
            Tok::Int(n) => {
                self.bump();
                let v = i64::try_from(n).map_err(|_| {
                    ParseError::syntax_class(
                        ErrorClass::IntegerOverflow,
                        "integer literal is too large",
                        span,
                    )
                    .with_help("integers are 64-bit signed; use a float literal for larger values")
                })?;
                Ok(self.lit(Literal::Int(v), span))
            }
            Tok::Float(x) => {
                self.bump();
                Ok(self.lit(Literal::Float(x), span))
            }
            Tok::BadNumber => Err(ParseError::syntax_class(
                ErrorClass::InvalidNumberLiteral,
                "invalid number literal",
                span,
            )),
            Tok::Str(s) => {
                self.bump();
                Ok(self.lit(Literal::String(s), span))
            }
            Tok::Param(p) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Parameter(p),
                    span,
                })
            }
            _ => Err(self.unexpected("an expression")),
        }
    }

    /// A parenthesized node followed by a relationship is a pattern predicate.
    fn try_pattern_predicate(&mut self) -> Option<Expr> {
        let save = self.pos;
        if let Ok(part) = self.pattern_chain()
            && !part.steps.is_empty()
        {
            return Some(Expr {
                span: part.span,
                kind: ExprKind::PatternPredicate(Box::new(part)),
            });
        }
        self.pos = save;
        None
    }

    fn paren_or_pattern(&mut self) -> PResult<Expr> {
        let start = self.span();
        if let Some(e) = self.try_pattern_predicate() {
            return Ok(e);
        }
        self.expect(&Tok::LParen)?;
        let mut e = self.expr()?;
        let end = self.expect(&Tok::RParen)?;
        e.span = start.to(end);
        Ok(e)
    }

    /// `[` was seen: list literal, list comprehension or pattern comprehension.
    fn bracket_expr(&mut self) -> PResult<Expr> {
        let start = self.expect(&Tok::LBracket)?;
        // [x IN list ...]
        if matches!(self.peek(), Tok::Word { text, quoted } if *quoted || !is_reserved(text))
            && self.is_kw_at(1, "IN")
        {
            let variable = self.variable("a variable name")?;
            self.expect_kw("IN")?;
            let list = self.expr()?;
            let filter = self.opt_where()?.map(Box::new);
            let map = if self.eat(&Tok::Pipe) {
                Some(Box::new(self.expr()?))
            } else {
                None
            };
            let end = self.expect(&Tok::RBracket)?;
            return Ok(Expr {
                kind: ExprKind::ListComprehension {
                    variable,
                    list: Box::new(list),
                    filter,
                    map,
                },
                span: start.to(end),
            });
        }
        // [pattern WHERE ... | map]
        if matches!(self.peek(), Tok::LParen)
            || (matches!(self.peek(), Tok::Word { .. }) && *self.peek_at(1) == Tok::Eq)
        {
            let save = self.pos;
            if let Ok(part) = self.pattern_part()
                && !part.steps.is_empty()
                && (self.is_kw("WHERE") || *self.peek() == Tok::Pipe)
            {
                let filter = self.opt_where()?.map(Box::new);
                self.expect(&Tok::Pipe)?;
                let map = self.expr()?;
                let end = self.expect(&Tok::RBracket)?;
                return Ok(Expr {
                    kind: ExprKind::PatternComprehension {
                        pattern: Box::new(part),
                        filter,
                        map: Box::new(map),
                    },
                    span: start.to(end),
                });
            }
            self.pos = save;
        }
        let mut items = Vec::new();
        if *self.peek() != Tok::RBracket {
            loop {
                items.push(self.expr()?);
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
        }
        let end = self.expect(&Tok::RBracket)?;
        Ok(Expr {
            kind: ExprKind::List(items),
            span: start.to(end),
        })
    }

    fn word_atom(&mut self, span: Span) -> PResult<Expr> {
        let Tok::Word { text, quoted } = self.peek().clone() else {
            return Err(self.unexpected("an expression"));
        };
        if quoted {
            if *self.peek_at(1) == Tok::LParen {
                return Err(ParseError::syntax("function names cannot be quoted", span));
            }
            self.bump();
            return Ok(Expr {
                kind: ExprKind::Variable(text),
                span,
            });
        }
        let up = text.to_ascii_uppercase();
        match up.as_str() {
            "TRUE" => {
                self.bump();
                return Ok(self.lit(Literal::Bool(true), span));
            }
            "FALSE" => {
                self.bump();
                return Ok(self.lit(Literal::Bool(false), span));
            }
            "NULL" => {
                self.bump();
                return Ok(self.lit(Literal::Null, span));
            }
            "CASE" => return self.case_expr(),
            "EXISTS" if *self.peek_at(1) == Tok::LBrace => {
                return self.exists_subquery();
            }
            "COUNT"
                if *self.peek_at(1) == Tok::LParen
                    && *self.peek_at(2) == Tok::Star
                    && *self.peek_at(3) == Tok::RParen =>
            {
                self.bump();
                self.bump();
                self.bump();
                self.bump();
                return Ok(Expr {
                    kind: ExprKind::CountStar,
                    span: self.since(span),
                });
            }
            "ALL" | "ANY" | "NONE" | "SINGLE"
                if *self.peek_at(1) == Tok::LParen
                    && matches!(self.peek_at(2), Tok::Word { .. })
                    && self.is_kw_at(3, "IN") =>
            {
                return self.quantified(&up);
            }
            "REDUCE" if *self.peek_at(1) == Tok::LParen => {
                return self.reduce();
            }
            "SHORTESTPATH" | "ALLSHORTESTPATHS" if *self.peek_at(1) == Tok::LParen => {
                let part = self.pattern_part()?;
                return Ok(Expr {
                    span: part.span,
                    kind: ExprKind::PatternPredicate(Box::new(part)),
                });
            }
            _ => {}
        }
        // Function call, possibly namespaced: a.b.c(...)
        if self.is_call_ahead() {
            return self.function_call();
        }
        if is_reserved(&text) {
            return Err(ParseError::syntax(
                format!("expected an expression, found the keyword `{text}`"),
                span,
            )
            .with_help(format!(
                "if `{text}` is meant as a name, quote it with backquotes: `{text}`"
            )));
        }
        self.bump();
        Ok(Expr {
            kind: ExprKind::Variable(text),
            span,
        })
    }

    /// Word (`.` Word)* `(`
    fn is_call_ahead(&self) -> bool {
        let mut i = 0;
        loop {
            if !matches!(self.peek_at(i), Tok::Word { .. }) {
                return false;
            }
            match self.peek_at(i + 1) {
                Tok::LParen => return true,
                Tok::Dot => i += 2,
                _ => return false,
            }
        }
    }

    fn function_call(&mut self) -> PResult<Expr> {
        let start = self.span();
        let mut name = self.schema_name("a function name")?.name;
        while self.eat(&Tok::Dot) {
            name.push('.');
            name.push_str(&self.schema_name("a function name part")?.name);
        }
        self.expect(&Tok::LParen)?;
        let distinct = self.eat_kw("DISTINCT");
        let mut args = Vec::new();
        if *self.peek() != Tok::RParen {
            loop {
                args.push(self.expr()?);
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
        }
        let end = self.expect(&Tok::RParen)?;
        Ok(Expr {
            kind: ExprKind::Call {
                name,
                distinct,
                args,
            },
            span: start.to(end),
        })
    }

    fn case_expr(&mut self) -> PResult<Expr> {
        let start = self.expect_kw("CASE")?;
        let operand = if self.is_kw("WHEN") {
            None
        } else {
            Some(Box::new(self.expr()?))
        };
        let mut whens = Vec::new();
        while self.eat_kw("WHEN") {
            let cond = self.expr()?;
            self.expect_kw("THEN")?;
            let result = self.expr()?;
            whens.push((cond, result));
        }
        if whens.is_empty() {
            return Err(self.unexpected("`WHEN`"));
        }
        let otherwise = if self.eat_kw("ELSE") {
            Some(Box::new(self.expr()?))
        } else {
            None
        };
        let end = self.expect_kw("END")?;
        Ok(Expr {
            kind: ExprKind::Case {
                operand,
                whens,
                otherwise,
            },
            span: start.to(end),
        })
    }

    fn quantified(&mut self, which: &str) -> PResult<Expr> {
        let start = self.span();
        self.bump();
        self.expect(&Tok::LParen)?;
        let variable = self.variable("a variable name")?;
        self.expect_kw("IN")?;
        let list = self.expr()?;
        let predicate = self.opt_where()?.map(Box::new);
        let end = self.expect(&Tok::RParen)?;
        let quantifier = match which {
            "ALL" => Quantifier::All,
            "ANY" => Quantifier::Any,
            "NONE" => Quantifier::None,
            _ => Quantifier::Single,
        };
        Ok(Expr {
            kind: ExprKind::Quantified {
                quantifier,
                variable,
                list: Box::new(list),
                predicate,
            },
            span: start.to(end),
        })
    }

    fn reduce(&mut self) -> PResult<Expr> {
        let start = self.span();
        self.bump();
        self.expect(&Tok::LParen)?;
        let accumulator = self.variable("an accumulator variable")?;
        self.expect(&Tok::Eq)?;
        let init = self.expr()?;
        self.expect(&Tok::Comma)?;
        let variable = self.variable("a variable name")?;
        self.expect_kw("IN")?;
        let list = self.expr()?;
        self.expect(&Tok::Pipe)?;
        let body = self.expr()?;
        let end = self.expect(&Tok::RParen)?;
        Ok(Expr {
            kind: ExprKind::Reduce {
                accumulator,
                init: Box::new(init),
                variable,
                list: Box::new(list),
                body: Box::new(body),
            },
            span: start.to(end),
        })
    }

    fn exists_subquery(&mut self) -> PResult<Expr> {
        let start = self.expect_kw("EXISTS")?;
        self.expect(&Tok::LBrace)?;
        let starts_query = matches!(self.peek(), Tok::Word { text, quoted: false }
            if CLAUSE_KEYWORDS[..12].iter().any(|k| text.eq_ignore_ascii_case(k)));
        let body = if starts_query {
            let qstart = self.span();
            let clauses = self.clauses()?;
            validate_clauses(&clauses, qstart, Ctx::Subquery)?;
            ExistsBody::Query(Box::new(Query {
                clauses,
                unions: Vec::new(),
                span: self.since(qstart),
            }))
        } else {
            let pattern = self.pattern()?;
            let where_clause = self.opt_where()?.map(Box::new);
            ExistsBody::Pattern {
                pattern,
                where_clause,
            }
        };
        let end = self.expect(&Tok::RBrace)?;
        Ok(Expr {
            kind: ExprKind::Exists(body),
            span: start.to(end),
        })
    }
}

struct Projection {
    distinct: bool,
    star: bool,
    items: Vec<ReturnItem>,
    order_by: Vec<SortItem>,
    skip: Option<Expr>,
    limit: Option<Expr>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Top,
    Subquery,
}

/// Clause-ordering rules of `SinglePartQuery` / `MultiPartQuery`.
fn validate_clauses(clauses: &[Clause], at: Span, ctx: Ctx) -> PResult<()> {
    let Some(last) = clauses.last() else {
        return Err(ParseError::syntax("expected a clause, found nothing", at)
            .with_help("a query starts with MATCH, CREATE, MERGE, UNWIND, WITH, CALL or RETURN"));
    };
    for (i, c) in clauses.iter().enumerate() {
        if matches!(c, Clause::Return(_)) && i + 1 != clauses.len() {
            return Err(ParseError::syntax(
                "RETURN must be the last clause of a query",
                clauses[i + 1].span(),
            )
            .with_related(c.span(), "this RETURN ends the query")
            .with_help("start a new query part with `WITH`, or remove the extra clause"));
        }
    }
    if ctx == Ctx::Top {
        match last {
            Clause::Return(_) | Clause::Call(_) => {}
            c if c.is_updating() => {}
            c => {
                return Err(ParseError::syntax(
                    format!(
                        "a query cannot end with {}; expected RETURN or an updating clause",
                        c.name()
                    ),
                    c.span(),
                )
                .with_help("add `RETURN ...` at the end"));
            }
        }
    }
    Ok(())
}

/// Rejects expression trees deeper than [`MAX_EXPR_DEPTH`] (iterative, so it cannot overflow).
fn check_depth(e: &Expr) -> PResult<()> {
    let mut stack: Vec<(&Expr, usize)> = vec![(e, 1)];
    while let Some((n, d)) = stack.pop() {
        if d > MAX_EXPR_DEPTH {
            return Err(
                ParseError::syntax("the expression is too deeply nested", n.span).with_help(
                    format!("expressions may be at most {MAX_EXPR_DEPTH} levels deep"),
                ),
            );
        }
        n.for_each_child(&mut |c| stack.push((c, d + 1)));
    }
    Ok(())
}
