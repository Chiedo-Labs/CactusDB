//! The abstract syntax tree. Every node that can be the target of a diagnostic carries a [`Span`].
//!
//! # Shape and stability
//!
//! The tree follows the openCypher 9 grammar. Enums and the structs most likely to grow are
//! `#[non_exhaustive]`, so adding GQL (ISO 39075) constructs later is not a breaking change. The
//! GQL direction shaped three decisions:
//!
//! * a [`Query`] is a *linear sequence of clauses* plus optional `UNION` branches; GQL's `NEXT`
//!   and composite statements map onto the same shape;
//! * labels and relationship types are lists of [`Ident`]s today; GQL label expressions
//!   (`A&B|!C`) will arrive as an additional optional field rather than a replacement;
//! * pattern parts carry their path variable, path mode (`shortestPath`) and range, which is what
//!   GQL path pattern prefixes and quantifiers generalize.

use std::fmt;

use crate::error::Span;

/// A parsed statement: a query, a `UNION` of queries, or a standalone `CALL`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Query {
    /// Clauses of the first (or only) query part, in source order.
    pub clauses: Vec<Clause>,
    /// Further `UNION [ALL]` parts; empty for a plain query.
    pub unions: Vec<UnionPart>,
    /// The whole statement.
    pub span: Span,
}

/// One `UNION [ALL] <query>` branch.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct UnionPart {
    /// `UNION ALL` (keeps duplicates) rather than `UNION`.
    pub all: bool,
    /// The clauses of this branch.
    pub clauses: Vec<Clause>,
    /// `UNION [ALL] ...` including the keyword.
    pub span: Span,
}

/// A clause.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Clause {
    /// `[OPTIONAL] MATCH pattern [WHERE expr]`
    Match(MatchClause),
    /// `UNWIND expr AS var`
    Unwind(UnwindClause),
    /// `CREATE pattern`
    Create(CreateClause),
    /// `MERGE part [ON CREATE|MATCH SET ...]`
    Merge(MergeClause),
    /// `SET item, ...`
    Set(SetClause),
    /// `REMOVE item, ...`
    Remove(RemoveClause),
    /// `[DETACH] DELETE expr, ...`
    Delete(DeleteClause),
    /// `WITH ...`
    With(WithClause),
    /// `RETURN ...`
    Return(ReturnClause),
    /// `CALL proc(args) [YIELD ...]`
    Call(CallClause),
}

impl Clause {
    /// The clause's source range.
    pub fn span(&self) -> Span {
        match self {
            Clause::Match(c) => c.span,
            Clause::Unwind(c) => c.span,
            Clause::Create(c) => c.span,
            Clause::Merge(c) => c.span,
            Clause::Set(c) => c.span,
            Clause::Remove(c) => c.span,
            Clause::Delete(c) => c.span,
            Clause::With(c) => c.span,
            Clause::Return(c) => c.span,
            Clause::Call(c) => c.span,
        }
    }

    /// The clause keyword for messages.
    pub fn name(&self) -> &'static str {
        match self {
            Clause::Match(m) if m.optional => "OPTIONAL MATCH",
            Clause::Match(_) => "MATCH",
            Clause::Unwind(_) => "UNWIND",
            Clause::Create(_) => "CREATE",
            Clause::Merge(_) => "MERGE",
            Clause::Set(_) => "SET",
            Clause::Remove(_) => "REMOVE",
            Clause::Delete(_) => "DELETE",
            Clause::With(_) => "WITH",
            Clause::Return(_) => "RETURN",
            Clause::Call(_) => "CALL",
        }
    }

    /// Whether the clause writes to the graph.
    pub fn is_updating(&self) -> bool {
        matches!(
            self,
            Clause::Create(_)
                | Clause::Merge(_)
                | Clause::Set(_)
                | Clause::Remove(_)
                | Clause::Delete(_)
        )
    }
}

/// `[OPTIONAL] MATCH pattern [WHERE expr]`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct MatchClause {
    /// `OPTIONAL MATCH`.
    pub optional: bool,
    /// The pattern to match.
    pub pattern: Pattern,
    /// Optional filter.
    pub where_clause: Option<Expr>,
    /// The whole clause.
    pub span: Span,
}

/// `UNWIND expr AS variable`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct UnwindClause {
    /// The list expression.
    pub expr: Expr,
    /// The bound variable.
    pub variable: Ident,
    /// The whole clause.
    pub span: Span,
}

/// `CREATE pattern`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct CreateClause {
    /// The pattern to create.
    pub pattern: Pattern,
    /// The whole clause.
    pub span: Span,
}

/// `MERGE part [ON MATCH SET ...] [ON CREATE SET ...]`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct MergeClause {
    /// The pattern to match or create.
    pub pattern: PatternPart,
    /// `ON CREATE` / `ON MATCH` actions in source order.
    pub actions: Vec<MergeAction>,
    /// The whole clause.
    pub span: Span,
}

/// `ON CREATE SET ...` or `ON MATCH SET ...`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct MergeAction {
    /// `ON MATCH` (true) or `ON CREATE` (false).
    pub on_match: bool,
    /// The assignments.
    pub items: Vec<SetItem>,
    /// The action including `ON`.
    pub span: Span,
}

/// `SET item, ...`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct SetClause {
    /// The assignments.
    pub items: Vec<SetItem>,
    /// The whole clause.
    pub span: Span,
}

/// One assignment of a `SET`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SetItem {
    /// `target.key = value`
    Property {
        /// The property access being assigned (`n.name`), always an [`ExprKind::Property`].
        target: Expr,
        /// The new value.
        value: Expr,
    },
    /// `n = {map}` (replace) or `n += {map}` (merge).
    Map {
        /// The entity variable.
        variable: Ident,
        /// `+=` (true) or `=` (false).
        add: bool,
        /// The map-valued expression.
        value: Expr,
    },
    /// `n:Label:Other`
    Labels {
        /// The node variable.
        variable: Ident,
        /// Labels to add.
        labels: Vec<Ident>,
    },
}

/// `REMOVE item, ...`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct RemoveClause {
    /// The things to remove.
    pub items: Vec<RemoveItem>,
    /// The whole clause.
    pub span: Span,
}

/// One item of a `REMOVE`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum RemoveItem {
    /// `n:Label`
    Labels {
        /// The node variable.
        variable: Ident,
        /// Labels to remove.
        labels: Vec<Ident>,
    },
    /// `n.key`
    Property(Expr),
}

/// `[DETACH] DELETE expr, ...`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct DeleteClause {
    /// `DETACH DELETE`.
    pub detach: bool,
    /// The entities to delete.
    pub exprs: Vec<Expr>,
    /// The whole clause.
    pub span: Span,
}

/// `WITH [DISTINCT] items [ORDER BY] [SKIP] [LIMIT] [WHERE]`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct WithClause {
    /// `DISTINCT` was given.
    pub distinct: bool,
    /// `WITH *` (items may follow: `WITH *, x AS y`).
    pub star: bool,
    /// Projected expressions.
    pub items: Vec<ReturnItem>,
    /// Sort keys.
    pub order_by: Vec<SortItem>,
    /// Rows to skip.
    pub skip: Option<Expr>,
    /// Maximum rows.
    pub limit: Option<Expr>,
    /// Filter applied after the projection.
    pub where_clause: Option<Expr>,
    /// The whole clause.
    pub span: Span,
}

/// `RETURN [DISTINCT] items [ORDER BY ...] [SKIP n] [LIMIT n]`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ReturnClause {
    /// `DISTINCT` was given.
    pub distinct: bool,
    /// `RETURN *` (items may follow).
    pub star: bool,
    /// Projected expressions.
    pub items: Vec<ReturnItem>,
    /// Sort keys.
    pub order_by: Vec<SortItem>,
    /// Rows to skip.
    pub skip: Option<Expr>,
    /// Maximum rows.
    pub limit: Option<Expr>,
    /// The whole clause.
    pub span: Span,
}

/// `CALL name(args) [YIELD ...]`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct CallClause {
    /// Dotted procedure name, for example `db.labels`.
    pub procedure: String,
    /// Location of the procedure name.
    pub name_span: Span,
    /// Explicit arguments; `None` for the implicit form `CALL proc` (standalone calls only).
    pub args: Option<Vec<Expr>>,
    /// The `YIELD` part.
    pub yield_clause: Option<YieldClause>,
    /// The whole clause.
    pub span: Span,
}

/// `YIELD * | item, ... [WHERE expr]`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct YieldClause {
    /// `YIELD *`.
    pub star: bool,
    /// Yielded fields.
    pub items: Vec<YieldItem>,
    /// Optional filter.
    pub where_clause: Option<Expr>,
    /// The whole `YIELD` part.
    pub span: Span,
}

/// `field [AS alias]`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct YieldItem {
    /// The procedure result field.
    pub field: Ident,
    /// The variable it binds when renamed.
    pub alias: Option<Ident>,
}

/// One projected expression with an optional alias.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ReturnItem {
    /// The expression.
    pub expr: Expr,
    /// `AS alias`.
    pub alias: Option<Ident>,
    /// The item as written (expression and alias); the default column name is its source text.
    pub span: Span,
}

/// One `ORDER BY` key.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct SortItem {
    /// The expression.
    pub expr: Expr,
    /// `DESC` / `DESCENDING`.
    pub descending: bool,
}

/// Comma-separated pattern parts.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Pattern {
    /// The parts.
    pub parts: Vec<PatternPart>,
    /// The whole pattern.
    pub span: Span,
}

/// Path selector of a pattern part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PathMode {
    /// One shortest path: `shortestPath(...)`.
    Shortest,
    /// All shortest paths: `allShortestPaths(...)`.
    AllShortest,
}

/// A chain `(a)-[r]->(b)-[s]->(c)`: a start node and zero or more steps, optionally named
/// (`p = ...`) and wrapped in a path selector.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct PatternPart {
    /// `p = ` path variable.
    pub variable: Option<Ident>,
    /// `shortestPath(...)` / `allShortestPaths(...)`.
    pub mode: Option<PathMode>,
    /// The first node.
    pub start: NodePattern,
    /// Each relationship with the node it leads to.
    pub steps: Vec<(RelPattern, NodePattern)>,
    /// The whole part.
    pub span: Span,
}

/// `(var:Label {key: value})`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct NodePattern {
    /// Variable name.
    pub variable: Option<Ident>,
    /// Labels (all must match).
    pub labels: Vec<Ident>,
    /// Property equality constraints from a literal map.
    pub properties: Vec<(Ident, Expr)>,
    /// A `$param` used instead of a literal map (`(n $props)`); only valid in `CREATE`.
    pub param_properties: Option<Ident>,
    /// A `{...}` map was written, even if empty (`(n {})`).
    pub has_properties: bool,
    /// The whole node pattern.
    pub span: Span,
}

/// `*`, `*2`, `*1..3`, `*..3`, `*2..`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RangeLength {
    /// Lower bound; `None` means the default of 1.
    pub min: Option<u64>,
    /// Upper bound; `None` means unbounded.
    pub max: Option<u64>,
    /// `*2` style: a single number that is both bounds (no `..`).
    pub exact: bool,
    /// The `*...` text.
    pub span: Span,
}

/// `-[var:TYPE|TYPE*1..3 {key: value}]->`
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct RelPattern {
    /// Variable name.
    pub variable: Option<Ident>,
    /// Types (any of); empty means any type.
    pub types: Vec<Ident>,
    /// Variable-length range, if any.
    pub length: Option<RangeLength>,
    /// Property equality constraints from a literal map.
    pub properties: Vec<(Ident, Expr)>,
    /// A `$param` used instead of a literal map.
    pub param_properties: Option<Ident>,
    /// A `{...}` map was written, even if empty.
    pub has_properties: bool,
    /// Direction relative to the left node.
    pub direction: Direction,
    /// Whether the `[...]` detail was written (`--` has none).
    pub has_detail: bool,
    /// The whole relationship pattern.
    pub span: Span,
}

/// Direction of a relationship pattern, relative to the node on its left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// `-->`
    Outgoing,
    /// `<--`
    Incoming,
    /// `--`
    Undirected,
    /// `<-->`: written with both arrowheads (matches either direction, rejected by `CREATE`).
    Both,
}

/// An identifier with its location.
#[derive(Debug, Clone, PartialEq)]
pub struct Ident {
    /// The name (backquotes removed).
    pub name: String,
    /// Where it was written.
    pub span: Span,
}

/// An expression.
#[derive(Debug, Clone, PartialEq)]
pub struct Expr {
    /// The shape.
    pub kind: ExprKind,
    /// The source range.
    pub span: Span,
}

/// Quantifier flavours of `all/any/none/single(x IN list WHERE ...)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quantifier {
    /// `all`
    All,
    /// `any`
    Any,
    /// `none`
    None,
    /// `single`
    Single,
}

/// The body of an existential subquery.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ExistsBody {
    /// `EXISTS { pattern [WHERE expr] }`
    Pattern {
        /// The pattern.
        pattern: Pattern,
        /// Optional filter.
        where_clause: Option<Box<Expr>>,
    },
    /// `EXISTS { MATCH ... RETURN ... }`
    Query(Box<Query>),
}

/// Expression shapes.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ExprKind {
    /// A literal value.
    Literal(Literal),
    /// A variable reference.
    Variable(String),
    /// `$name` or `$0`
    Parameter(String),
    /// `expr.key`
    Property(Box<Expr>, Ident),
    /// `[a, b, c]`
    List(Vec<Expr>),
    /// `{a: 1, b: 2}`
    Map(Vec<(Ident, Expr)>),
    /// `expr[index]`
    Index(Box<Expr>, Box<Expr>),
    /// `expr[from..to]` (either bound may be missing)
    Slice {
        /// The sliced list.
        expr: Box<Expr>,
        /// Lower bound.
        from: Option<Box<Expr>>,
        /// Upper bound.
        to: Option<Box<Expr>>,
    },
    /// Prefix operator.
    Unary(UnaryOp, Box<Expr>),
    /// Infix operator.
    Binary(BinaryOp, Box<Expr>, Box<Expr>),
    /// A chain of two or more comparisons, `a < b <= c`, meaning `a < b AND b <= c` with each
    /// operand evaluated once. `operands.len() == ops.len() + 1`, and `ops.len() >= 2`.
    Chain {
        /// The operands in order.
        operands: Vec<Expr>,
        /// The comparison operators between them.
        ops: Vec<BinaryOp>,
    },
    /// `expr IS NULL` (`negated == false`) or `expr IS NOT NULL`.
    IsNull {
        /// The tested expression.
        expr: Box<Expr>,
        /// `IS NOT NULL`.
        negated: bool,
    },
    /// `expr:Label:Other`
    HasLabels(Box<Expr>, Vec<Ident>),
    /// `name(args)`, `ns.name(args)`; `count(*)` is [`ExprKind::CountStar`].
    Call {
        /// Function name as written, dotted if namespaced.
        name: String,
        /// `DISTINCT` inside the parentheses.
        distinct: bool,
        /// Arguments.
        args: Vec<Expr>,
    },
    /// `count(*)`
    CountStar,
    /// `CASE [operand] WHEN .. THEN .. [ELSE ..] END`
    Case {
        /// Simple-form operand.
        operand: Option<Box<Expr>>,
        /// `WHEN`/`THEN` pairs.
        whens: Vec<(Expr, Expr)>,
        /// `ELSE` result.
        otherwise: Option<Box<Expr>>,
    },
    /// `[x IN list WHERE pred | map]`
    ListComprehension {
        /// The iteration variable.
        variable: Ident,
        /// The source list.
        list: Box<Expr>,
        /// Optional filter.
        filter: Option<Box<Expr>>,
        /// Optional projection.
        map: Option<Box<Expr>>,
    },
    /// `[p = (a)-->(b) WHERE pred | map]`
    PatternComprehension {
        /// The pattern (its `variable` is the optional path variable).
        pattern: Box<PatternPart>,
        /// Optional filter.
        filter: Option<Box<Expr>>,
        /// The projection.
        map: Box<Expr>,
    },
    /// `all(x IN list WHERE pred)` and friends.
    Quantified {
        /// Which quantifier.
        quantifier: Quantifier,
        /// The iteration variable.
        variable: Ident,
        /// The source list.
        list: Box<Expr>,
        /// The predicate.
        predicate: Option<Box<Expr>>,
    },
    /// `reduce(acc = init, x IN list | body)`
    Reduce {
        /// The accumulator variable.
        accumulator: Ident,
        /// Its initial value.
        init: Box<Expr>,
        /// The iteration variable.
        variable: Ident,
        /// The source list.
        list: Box<Expr>,
        /// The step expression.
        body: Box<Expr>,
    },
    /// A relationship pattern used as a boolean predicate, `(a)-[:R]->(b)`.
    PatternPredicate(Box<PatternPart>),
    /// `EXISTS { ... }`
    Exists(ExistsBody),
}

/// A literal.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    /// `null`
    Null,
    /// `true` / `false`
    Bool(bool),
    /// Integer.
    Int(i64),
    /// Float.
    Float(f64),
    /// String.
    String(String),
}

/// Prefix operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// `NOT`
    Not,
    /// `-`
    Neg,
    /// `+`
    Pos,
}

/// Infix operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BinaryOp {
    /// `OR`
    Or,
    /// `XOR`
    Xor,
    /// `AND`
    And,
    /// `=`
    Eq,
    /// `<>`
    Ne,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
    /// `IN`
    In,
    /// `STARTS WITH`
    StartsWith,
    /// `ENDS WITH`
    EndsWith,
    /// `CONTAINS`
    Contains,
    /// `=~` (regular expression match; a documented extension)
    RegexMatch,
    /// `+`
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `/`
    Div,
    /// `%`
    Mod,
    /// `^`
    Pow,
}

impl BinaryOp {
    /// The operator as written (keywords upper-case).
    pub fn symbol(self) -> &'static str {
        match self {
            BinaryOp::Or => "OR",
            BinaryOp::Xor => "XOR",
            BinaryOp::And => "AND",
            BinaryOp::Eq => "=",
            BinaryOp::Ne => "<>",
            BinaryOp::Lt => "<",
            BinaryOp::Le => "<=",
            BinaryOp::Gt => ">",
            BinaryOp::Ge => ">=",
            BinaryOp::In => "IN",
            BinaryOp::StartsWith => "STARTS WITH",
            BinaryOp::EndsWith => "ENDS WITH",
            BinaryOp::Contains => "CONTAINS",
            BinaryOp::RegexMatch => "=~",
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::Mod => "%",
            BinaryOp::Pow => "^",
        }
    }

    /// `=`, `<>`, `<`, `<=`, `>`, `>=`.
    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
        )
    }
}

/// Canonical text of an expression: fully parenthesized operators, keywords upper-case, spans
/// ignored. Two expressions that print the same are semantically identical, which the engine
/// uses to match `ORDER BY` keys against `RETURN` items. For readable, re-parsable output use the
/// pretty-printer ([`crate::to_cypher`]).
impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        crate::printer::write_canonical(f, self)
    }
}

impl Expr {
    /// Calls `f` for every direct sub-expression, including the expressions inside patterns
    /// (property maps) and subquery filters. Use it to write visitors without a full trait.
    ///
    /// Clauses inside an `EXISTS { ... }` subquery are not visited; use [`Clause`] traversal
    /// for those.
    pub fn for_each_child<'a>(&'a self, f: &mut dyn FnMut(&'a Expr)) {
        fn pattern_part<'a>(p: &'a PatternPart, f: &mut dyn FnMut(&'a Expr)) {
            for (_, e) in &p.start.properties {
                f(e);
            }
            for (rel, node) in &p.steps {
                for (_, e) in &rel.properties {
                    f(e);
                }
                for (_, e) in &node.properties {
                    f(e);
                }
            }
        }
        match &self.kind {
            ExprKind::Literal(_)
            | ExprKind::Variable(_)
            | ExprKind::Parameter(_)
            | ExprKind::CountStar => {}
            ExprKind::Property(e, _)
            | ExprKind::Unary(_, e)
            | ExprKind::IsNull { expr: e, .. }
            | ExprKind::HasLabels(e, _) => f(e),
            ExprKind::List(items) => items.iter().for_each(f),
            ExprKind::Map(entries) => entries.iter().for_each(|(_, e)| f(e)),
            ExprKind::Index(a, b) | ExprKind::Binary(_, a, b) => {
                f(a);
                f(b);
            }
            ExprKind::Slice { expr, from, to } => {
                f(expr);
                if let Some(e) = from {
                    f(e);
                }
                if let Some(e) = to {
                    f(e);
                }
            }
            ExprKind::Chain { operands, .. } => operands.iter().for_each(f),
            ExprKind::Call { args, .. } => args.iter().for_each(f),
            ExprKind::Case {
                operand,
                whens,
                otherwise,
            } => {
                if let Some(e) = operand {
                    f(e);
                }
                for (c, r) in whens {
                    f(c);
                    f(r);
                }
                if let Some(e) = otherwise {
                    f(e);
                }
            }
            ExprKind::ListComprehension {
                list, filter, map, ..
            } => {
                f(list);
                if let Some(e) = filter {
                    f(e);
                }
                if let Some(e) = map {
                    f(e);
                }
            }
            ExprKind::PatternComprehension {
                pattern,
                filter,
                map,
            } => {
                pattern_part(pattern, f);
                if let Some(e) = filter {
                    f(e);
                }
                f(map);
            }
            ExprKind::Quantified {
                list, predicate, ..
            } => {
                f(list);
                if let Some(e) = predicate {
                    f(e);
                }
            }
            ExprKind::Reduce {
                init, list, body, ..
            } => {
                f(init);
                f(list);
                f(body);
            }
            ExprKind::PatternPredicate(p) => pattern_part(p, f),
            ExprKind::Exists(ExistsBody::Pattern {
                pattern,
                where_clause,
            }) => {
                for part in &pattern.parts {
                    pattern_part(part, f);
                }
                if let Some(e) = where_clause {
                    f(e);
                }
            }
            ExprKind::Exists(ExistsBody::Query(_)) => {}
        }
    }
}
