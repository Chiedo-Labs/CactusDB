//! Pretty-printer and canonical expression text.
//!
//! [`to_cypher`] turns an AST back into openCypher with *minimal* parentheses. It is the inverse
//! of the parser up to whitespace, comments, keyword case and redundant parentheses:
//! `parse(to_cypher(parse(q)))` has the same tree as `parse(q)` (spans aside). The round-trip
//! property is what the property-based and corpus tests check.
//!
//! The canonical form used by `Display for Expr` is the same printer in a mode that fully
//! parenthesizes operators and lower-cases function names.

use std::fmt::{self, Write};

use crate::ast::*;
use crate::lexer::{is_ident_continue, is_ident_start};

/// Prints a statement as openCypher, one clause per line.
pub fn to_cypher(query: &Query) -> String {
    let mut p = Printer::new(false);
    p.query(query, "\n");
    p.out
}

/// Prints an expression as openCypher with minimal parentheses.
pub fn expr_to_cypher(expr: &Expr) -> String {
    let mut p = Printer::new(false);
    p.expr(expr, 0);
    p.out
}

impl fmt::Display for Query {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&to_cypher(self))
    }
}

pub(crate) fn write_canonical(f: &mut fmt::Formatter<'_>, e: &Expr) -> fmt::Result {
    let mut p = Printer::new(true);
    p.expr(e, 0);
    f.write_str(&p.out)
}

// Precedence levels, low to high.
const P_OR: u8 = 1;
const P_XOR: u8 = 2;
const P_AND: u8 = 3;
const P_NOT: u8 = 4;
const P_CMP: u8 = 5;
/// `IN`, `STARTS WITH`, `ENDS WITH`, `CONTAINS`, `=~`, `IS [NOT] NULL`: tighter than comparisons.
const P_PRED: u8 = 6;
const P_ADD: u8 = 7;
const P_MUL: u8 = 8;
const P_POW: u8 = 9;
const P_UNARY: u8 = 10;
const P_POSTFIX: u8 = 11;
const P_ATOM: u8 = 12;

fn op_prec(op: BinaryOp) -> u8 {
    match op {
        BinaryOp::Or => P_OR,
        BinaryOp::Xor => P_XOR,
        BinaryOp::And => P_AND,
        BinaryOp::Add | BinaryOp::Sub => P_ADD,
        BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => P_MUL,
        BinaryOp::Pow => P_POW,
        BinaryOp::In
        | BinaryOp::StartsWith
        | BinaryOp::EndsWith
        | BinaryOp::Contains
        | BinaryOp::RegexMatch => P_PRED,
        _ => P_CMP,
    }
}

fn prec(e: &Expr) -> u8 {
    match &e.kind {
        ExprKind::Binary(op, ..) => op_prec(*op),
        ExprKind::Chain { .. } => P_CMP,
        ExprKind::IsNull { .. } => P_PRED,
        ExprKind::Unary(UnaryOp::Not, _) => P_NOT,
        ExprKind::Unary(..) => P_UNARY,
        ExprKind::Literal(Literal::Int(i)) if *i < 0 => P_UNARY,
        ExprKind::Literal(Literal::Float(x)) if x.is_sign_negative() => P_UNARY,
        ExprKind::Property(..)
        | ExprKind::Index(..)
        | ExprKind::Slice { .. }
        | ExprKind::HasLabels(..) => P_POSTFIX,
        _ => P_ATOM,
    }
}

fn is_cmp_level_comparison(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Binary(op, ..) => op.is_comparison(),
        ExprKind::Chain { .. } => true,
        _ => false,
    }
}

/// Whether `name` can be written without backquotes.
fn plain_ident(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(is_ident_start) && chars.all(is_ident_continue)
}

fn quoted(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// A variable or alias: reserved words need backquotes.
fn var_name(name: &str) -> String {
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
    if plain_ident(name) && !RESERVED.iter().any(|r| name.eq_ignore_ascii_case(r)) {
        name.to_string()
    } else {
        quoted(name)
    }
}

/// A label, relationship type or property key: any word may stay unquoted.
fn schema_name(name: &str) -> String {
    if plain_ident(name) {
        name.to_string()
    } else {
        quoted(name)
    }
}

struct Printer {
    out: String,
    canonical: bool,
}

impl Printer {
    fn new(canonical: bool) -> Self {
        Self {
            out: String::new(),
            canonical,
        }
    }

    fn w(&mut self, s: &str) {
        self.out.push_str(s);
    }

    fn list<T>(&mut self, items: &[T], sep: &str, mut f: impl FnMut(&mut Self, &T)) {
        for (i, it) in items.iter().enumerate() {
            if i > 0 {
                self.w(sep);
            }
            f(self, it);
        }
    }

    fn query(&mut self, q: &Query, sep: &str) {
        self.clauses(&q.clauses, sep);
        for u in &q.unions {
            self.w(sep);
            self.w(if u.all { "UNION ALL" } else { "UNION" });
            self.w(sep);
            self.clauses(&u.clauses, sep);
        }
    }

    fn clauses(&mut self, clauses: &[Clause], sep: &str) {
        self.list(clauses, sep, |p, c| p.clause(c));
    }

    fn clause(&mut self, c: &Clause) {
        match c {
            Clause::Match(m) => {
                self.w(if m.optional {
                    "OPTIONAL MATCH "
                } else {
                    "MATCH "
                });
                self.pattern(&m.pattern);
                if let Some(w) = &m.where_clause {
                    self.w(" WHERE ");
                    self.expr(w, 0);
                }
            }
            Clause::Unwind(u) => {
                self.w("UNWIND ");
                self.expr(&u.expr, 0);
                self.w(" AS ");
                self.w(&var_name(&u.variable.name));
            }
            Clause::Create(c) => {
                self.w("CREATE ");
                self.pattern(&c.pattern);
            }
            Clause::Merge(m) => {
                self.w("MERGE ");
                self.part(&m.pattern);
                for a in &m.actions {
                    self.w(if a.on_match {
                        " ON MATCH SET "
                    } else {
                        " ON CREATE SET "
                    });
                    self.set_items(&a.items);
                }
            }
            Clause::Set(s) => {
                self.w("SET ");
                self.set_items(&s.items);
            }
            Clause::Remove(r) => {
                self.w("REMOVE ");
                self.list(&r.items, ", ", |p, it| match it {
                    RemoveItem::Labels { variable, labels } => {
                        p.w(&var_name(&variable.name));
                        p.labels(labels);
                    }
                    RemoveItem::Property(e) => p.expr(e, P_POSTFIX),
                });
            }
            Clause::Delete(d) => {
                self.w(if d.detach {
                    "DETACH DELETE "
                } else {
                    "DELETE "
                });
                self.list(&d.exprs, ", ", |p, e| p.expr(e, 0));
            }
            Clause::With(w) => {
                self.w("WITH ");
                self.projection(w.distinct, w.star, &w.items, &w.order_by, &w.skip, &w.limit);
                if let Some(e) = &w.where_clause {
                    self.w(" WHERE ");
                    self.expr(e, 0);
                }
            }
            Clause::Return(r) => {
                self.w("RETURN ");
                self.projection(r.distinct, r.star, &r.items, &r.order_by, &r.skip, &r.limit);
            }
            Clause::Call(c) => {
                self.w("CALL ");
                self.w(&c
                    .procedure
                    .split('.')
                    .map(schema_name)
                    .collect::<Vec<_>>()
                    .join("."));
                if let Some(args) = &c.args {
                    self.w("(");
                    self.list(args, ", ", |p, e| p.expr(e, 0));
                    self.w(")");
                }
                if let Some(y) = &c.yield_clause {
                    self.w(" YIELD ");
                    if y.star {
                        self.w("*");
                    }
                    self.list(&y.items, ", ", |p, it| {
                        p.w(&schema_name(&it.field.name));
                        if let Some(a) = &it.alias {
                            p.w(" AS ");
                            p.w(&var_name(&a.name));
                        }
                    });
                    if let Some(e) = &y.where_clause {
                        self.w(" WHERE ");
                        self.expr(e, 0);
                    }
                }
            }
        }
    }

    fn set_items(&mut self, items: &[SetItem]) {
        self.list(items, ", ", |p, it| match it {
            SetItem::Property { target, value } => {
                p.expr(target, P_POSTFIX);
                p.w(" = ");
                p.expr(value, 0);
            }
            SetItem::Map {
                variable,
                add,
                value,
            } => {
                p.w(&var_name(&variable.name));
                p.w(if *add { " += " } else { " = " });
                p.expr(value, 0);
            }
            SetItem::Labels { variable, labels } => {
                p.w(&var_name(&variable.name));
                p.labels(labels);
            }
        });
    }

    fn projection(
        &mut self,
        distinct: bool,
        star: bool,
        items: &[ReturnItem],
        order_by: &[SortItem],
        skip: &Option<Expr>,
        limit: &Option<Expr>,
    ) {
        if distinct {
            self.w("DISTINCT ");
        }
        if star {
            self.w("*");
            if !items.is_empty() {
                self.w(", ");
            }
        }
        self.list(items, ", ", |p, it| {
            p.expr(&it.expr, 0);
            if let Some(a) = &it.alias {
                p.w(" AS ");
                p.w(&var_name(&a.name));
            }
        });
        if !order_by.is_empty() {
            self.w(" ORDER BY ");
            self.list(order_by, ", ", |p, s| {
                p.expr(&s.expr, 0);
                if s.descending {
                    p.w(" DESC");
                }
            });
        }
        if let Some(e) = skip {
            self.w(" SKIP ");
            self.expr(e, 0);
        }
        if let Some(e) = limit {
            self.w(" LIMIT ");
            self.expr(e, 0);
        }
    }

    fn labels(&mut self, labels: &[Ident]) {
        for l in labels {
            self.w(":");
            self.w(&schema_name(&l.name));
        }
    }

    fn pattern(&mut self, p: &Pattern) {
        self.list(&p.parts, ", ", |pr, part| pr.part(part));
    }

    fn part(&mut self, p: &PatternPart) {
        if let Some(v) = &p.variable {
            self.w(&var_name(&v.name));
            self.w(" = ");
        }
        match p.mode {
            Some(PathMode::Shortest) => self.w("shortestPath("),
            Some(PathMode::AllShortest) => self.w("allShortestPaths("),
            None => {}
        }
        self.node(&p.start);
        for (r, n) in &p.steps {
            self.rel(r);
            self.node(n);
        }
        if p.mode.is_some() {
            self.w(")");
        }
    }

    fn props(&mut self, props: &[(Ident, Expr)], param: &Option<Ident>, written: bool) {
        if let Some(p) = param {
            self.w(" ");
            self.w(&param_text(&p.name));
        } else if written || !props.is_empty() {
            self.w(" ");
            self.map(props);
        }
    }

    fn map(&mut self, entries: &[(Ident, Expr)]) {
        self.w("{");
        self.list(entries, ", ", |p, (k, v)| {
            p.w(&schema_name(&k.name));
            p.w(": ");
            p.expr(v, 0);
        });
        self.w("}");
    }

    fn node(&mut self, n: &NodePattern) {
        self.w("(");
        if let Some(v) = &n.variable {
            self.w(&var_name(&v.name));
        }
        self.labels(&n.labels);
        if n.variable.is_none() && n.labels.is_empty() {
            // `({k: 1})`: no leading space
            if let Some(p) = &n.param_properties {
                self.w(&param_text(&p.name));
            } else if n.has_properties || !n.properties.is_empty() {
                self.map(&n.properties);
            }
        } else {
            self.props(&n.properties, &n.param_properties, n.has_properties);
        }
        self.w(")");
    }

    fn rel(&mut self, r: &RelPattern) {
        let left = matches!(r.direction, Direction::Incoming | Direction::Both);
        let right = matches!(r.direction, Direction::Outgoing | Direction::Both);
        self.w(if left { "<-" } else { "-" });
        let detail = r.has_detail
            || r.variable.is_some()
            || !r.types.is_empty()
            || r.length.is_some()
            || !r.properties.is_empty()
            || r.has_properties
            || r.param_properties.is_some();
        if detail {
            self.w("[");
            if let Some(v) = &r.variable {
                self.w(&var_name(&v.name));
            }
            if !r.types.is_empty() {
                self.w(":");
                self.list(&r.types, "|", |p, t| p.w(&schema_name(&t.name)));
            }
            if let Some(len) = &r.length {
                self.w("*");
                match (len.min, len.max, len.exact) {
                    (Some(a), Some(_), true) => self.w(&a.to_string()),
                    (a, b, _) => {
                        if let Some(a) = a {
                            self.w(&a.to_string());
                        }
                        if a.is_some() || b.is_some() {
                            self.w("..");
                        }
                        if let Some(b) = b {
                            self.w(&b.to_string());
                        }
                    }
                }
            }
            let has_head = r.variable.is_some() || !r.types.is_empty() || r.length.is_some();
            if has_head {
                self.props(&r.properties, &r.param_properties, r.has_properties);
            } else if let Some(p) = &r.param_properties {
                self.w(&param_text(&p.name));
            } else if r.has_properties || !r.properties.is_empty() {
                self.map(&r.properties);
            }
            self.w("]");
        }
        self.w(if right { "->" } else { "-" });
    }

    fn paren(&mut self, need: bool, f: impl FnOnce(&mut Self)) {
        if need {
            self.w("(");
        }
        f(self);
        if need {
            self.w(")");
        }
    }

    /// Prints `e`, parenthesizing if its precedence is below `min`.
    fn expr(&mut self, e: &Expr, min: u8) {
        if self.canonical {
            return self.canonical_expr(e);
        }
        let p = prec(e);
        let wrap = p < min;
        self.paren(wrap, |s| s.expr_inner(e));
    }

    /// The base of a postfix operation: HasLabels cannot be a base, and nothing below postfix.
    fn base(&mut self, e: &Expr) {
        let bad = matches!(e.kind, ExprKind::HasLabels(..)) || prec(e) < P_POSTFIX;
        self.paren(bad, |s| s.expr_inner(e));
    }

    /// A thin dispatcher: each arm that needs locals lives in its own function so that recursion
    /// through nested expressions uses little stack per level.
    fn expr_inner(&mut self, e: &Expr) {
        match &e.kind {
            ExprKind::Literal(l) => self.literal(l),
            ExprKind::Variable(v) => self.w(&var_name(v)),
            ExprKind::Parameter(p) => self.w(&param_text(p)),
            ExprKind::Property(b, k) => {
                self.base(b);
                self.w(".");
                self.w(&schema_name(&k.name));
            }
            ExprKind::List(items) => {
                self.w("[");
                self.list(items, ", ", |p, e| p.expr(e, 0));
                self.w("]");
            }
            ExprKind::Map(entries) => self.map(entries),
            ExprKind::Index(b, i) => {
                self.base(b);
                self.w("[");
                self.expr(i, 0);
                self.w("]");
            }
            ExprKind::Slice { expr, from, to } => self.slice(expr, from.as_deref(), to.as_deref()),
            ExprKind::Unary(op, x) => self.unary(*op, x),
            ExprKind::Binary(..) => self.binary(e),
            ExprKind::Chain { operands, ops } => self.chain(operands, ops),
            ExprKind::IsNull { expr, negated } => {
                let ok = prec(expr) >= P_PRED;
                self.paren(!ok, |s| s.expr_inner(expr));
                self.w(if *negated { " IS NOT NULL" } else { " IS NULL" });
            }
            ExprKind::HasLabels(b, labels) => {
                self.base(b);
                self.labels(labels);
            }
            ExprKind::Call {
                name,
                distinct,
                args,
            } => self.call(name, *distinct, args),
            ExprKind::CountStar => self.w("count(*)"),
            ExprKind::Case {
                operand,
                whens,
                otherwise,
            } => self.case(operand.as_deref(), whens, otherwise.as_deref()),
            ExprKind::ListComprehension {
                variable,
                list,
                filter,
                map,
            } => self.list_comprehension(variable, list, filter.as_deref(), map.as_deref()),
            ExprKind::PatternComprehension {
                pattern,
                filter,
                map,
            } => self.pattern_comprehension(pattern, filter.as_deref(), map),
            ExprKind::Quantified {
                quantifier,
                variable,
                list,
                predicate,
            } => self.quantified(*quantifier, variable, list, predicate.as_deref()),
            ExprKind::Reduce {
                accumulator,
                init,
                variable,
                list,
                body,
            } => self.reduce(accumulator, init, variable, list, body),
            ExprKind::PatternPredicate(p) => self.part(p),
            ExprKind::Exists(body) => self.exists(body),
        }
    }

    fn slice(&mut self, expr: &Expr, from: Option<&Expr>, to: Option<&Expr>) {
        self.base(expr);
        self.w("[");
        if let Some(f) = from {
            self.expr(f, 0);
        }
        self.w("..");
        if let Some(t) = to {
            self.expr(t, 0);
        }
        self.w("]");
    }

    fn unary(&mut self, op: UnaryOp, x: &Expr) {
        let (text, min) = match op {
            UnaryOp::Not => ("NOT ", P_NOT),
            UnaryOp::Neg => ("-", P_UNARY),
            UnaryOp::Pos => ("+", P_UNARY),
        };
        self.w(text);
        let start = self.out.len();
        self.expr(x, min);
        if op != UnaryOp::Not && self.out[start..].starts_with(['-', '+']) {
            self.out.insert(start, ' ');
        }
    }

    /// Binary operators associate to the left; the left spine of same-precedence operators is
    /// printed iteratively so long chains need no recursion.
    fn binary(&mut self, e: &Expr) {
        let mut spine: Vec<(BinaryOp, &Expr)> = Vec::new();
        let mut cur = e;
        let first_op = match &e.kind {
            ExprKind::Binary(op, ..) => *op,
            _ => return,
        };
        let family = op_prec(first_op);
        while let ExprKind::Binary(op, a, b) = &cur.kind {
            if op_prec(*op) != family {
                break;
            }
            // Comparison-after-comparison on the left needs parentheses, so it ends the spine.
            if family == P_CMP && op.is_comparison() && is_cmp_level_comparison(a) {
                spine.push((*op, b));
                cur = a;
                break;
            }
            spine.push((*op, b));
            cur = a;
        }
        // `cur` is the leftmost operand of the spine.
        if family == P_CMP {
            let left_ok = prec(cur) >= P_PRED
                || (prec(cur) == P_CMP
                    && !(spine.last().is_some_and(|(op, _)| op.is_comparison())
                        && is_cmp_level_comparison(cur)));
            self.paren(!left_ok, |s| s.expr_inner(cur));
        } else {
            self.expr(cur, family);
        }
        for (op, b) in spine.iter().rev() {
            self.w(" ");
            self.w(op.symbol());
            self.w(" ");
            self.expr(b, if family == P_CMP { P_PRED } else { family + 1 });
        }
    }

    fn chain(&mut self, operands: &[Expr], ops: &[BinaryOp]) {
        for (i, o) in operands.iter().enumerate() {
            if i == 0 {
                let left_ok =
                    prec(o) >= P_PRED || (prec(o) == P_CMP && !is_cmp_level_comparison(o));
                self.paren(!left_ok, |s| s.expr_inner(o));
            } else {
                self.w(" ");
                self.w(ops[i - 1].symbol());
                self.w(" ");
                self.expr(o, P_PRED);
            }
        }
    }

    fn call(&mut self, name: &str, distinct: bool, args: &[Expr]) {
        self.w(&name
            .split('.')
            .map(schema_name)
            .collect::<Vec<_>>()
            .join("."));
        self.w("(");
        if distinct {
            self.w("DISTINCT ");
        }
        self.list(args, ", ", |p, e| p.expr(e, 0));
        self.w(")");
    }

    fn case(&mut self, operand: Option<&Expr>, whens: &[(Expr, Expr)], otherwise: Option<&Expr>) {
        self.w("CASE");
        if let Some(o) = operand {
            self.w(" ");
            self.expr(o, 0);
        }
        for (c, r) in whens {
            self.w(" WHEN ");
            self.expr(c, 0);
            self.w(" THEN ");
            self.expr(r, 0);
        }
        if let Some(o) = otherwise {
            self.w(" ELSE ");
            self.expr(o, 0);
        }
        self.w(" END");
    }

    fn list_comprehension(
        &mut self,
        variable: &Ident,
        list: &Expr,
        filter: Option<&Expr>,
        map: Option<&Expr>,
    ) {
        self.w("[");
        self.w(&var_name(&variable.name));
        self.w(" IN ");
        self.expr(list, 0);
        if let Some(f) = filter {
            self.w(" WHERE ");
            self.expr(f, 0);
        }
        if let Some(m) = map {
            self.w(" | ");
            self.expr(m, 0);
        }
        self.w("]");
    }

    fn pattern_comprehension(&mut self, pattern: &PatternPart, filter: Option<&Expr>, map: &Expr) {
        self.w("[");
        self.part(pattern);
        if let Some(f) = filter {
            self.w(" WHERE ");
            self.expr(f, 0);
        }
        self.w(" | ");
        self.expr(map, 0);
        self.w("]");
    }

    fn quantified(
        &mut self,
        quantifier: Quantifier,
        variable: &Ident,
        list: &Expr,
        predicate: Option<&Expr>,
    ) {
        self.w(match quantifier {
            Quantifier::All => "all(",
            Quantifier::Any => "any(",
            Quantifier::None => "none(",
            Quantifier::Single => "single(",
        });
        self.w(&var_name(&variable.name));
        self.w(" IN ");
        self.expr(list, 0);
        if let Some(p) = predicate {
            self.w(" WHERE ");
            self.expr(p, 0);
        }
        self.w(")");
    }

    fn reduce(
        &mut self,
        accumulator: &Ident,
        init: &Expr,
        variable: &Ident,
        list: &Expr,
        body: &Expr,
    ) {
        self.w("reduce(");
        self.w(&var_name(&accumulator.name));
        self.w(" = ");
        self.expr(init, 0);
        self.w(", ");
        self.w(&var_name(&variable.name));
        self.w(" IN ");
        self.expr(list, 0);
        self.w(" | ");
        self.expr(body, 0);
        self.w(")");
    }

    fn exists(&mut self, body: &ExistsBody) {
        self.w("EXISTS { ");
        match body {
            ExistsBody::Pattern {
                pattern,
                where_clause,
            } => {
                self.pattern(pattern);
                if let Some(w) = where_clause {
                    self.w(" WHERE ");
                    self.expr(w, 0);
                }
            }
            ExistsBody::Query(q) => self.query(q, " "),
        }
        self.w(" }");
    }

    fn literal(&mut self, l: &Literal) {
        match l {
            Literal::Null => self.w("null"),
            Literal::Bool(b) => self.w(if *b { "true" } else { "false" }),
            Literal::Int(i) => {
                let _ = write!(self.out, "{i}");
            }
            Literal::Float(x) => {
                let _ = write!(self.out, "{x:?}");
            }
            Literal::String(s) => {
                self.out.push('\'');
                for c in s.chars() {
                    match c {
                        '\\' => self.out.push_str("\\\\"),
                        '\'' => self.out.push_str("\\'"),
                        '\n' => self.out.push_str("\\n"),
                        '\t' => self.out.push_str("\\t"),
                        '\r' => self.out.push_str("\\r"),
                        '\u{8}' => self.out.push_str("\\b"),
                        '\u{c}' => self.out.push_str("\\f"),
                        c if (c as u32) < 0x20 => {
                            let _ = write!(self.out, "\\u{:04x}", c as u32);
                        }
                        c => self.out.push(c),
                    }
                }
                self.out.push('\'');
            }
        }
    }

    /// Fully parenthesized, spans ignored, function names lower-cased.
    fn canonical_expr(&mut self, e: &Expr) {
        // Left-deep spines (`a + b + c`, `a.b.c`, `a IS NULL IS NULL`) are flattened so that long
        // chains need no recursion.
        enum Step<'x> {
            Bin(BinaryOp, &'x Expr),
            Prop(&'x str),
            IsNull(bool),
        }
        let mut spine: Vec<Step<'_>> = Vec::new();
        let mut cur = e;
        loop {
            match &cur.kind {
                ExprKind::Binary(op, a, b) => {
                    spine.push(Step::Bin(*op, b));
                    cur = a;
                }
                ExprKind::Property(b, k) => {
                    spine.push(Step::Prop(&k.name));
                    cur = b;
                }
                ExprKind::IsNull { expr, negated } => {
                    spine.push(Step::IsNull(*negated));
                    cur = expr;
                }
                _ => break,
            }
        }
        if !spine.is_empty() {
            for s in &spine {
                if !matches!(s, Step::Prop(_)) {
                    self.w("(");
                }
            }
            self.canonical_leaf(cur);
            for s in spine.iter().rev() {
                match s {
                    Step::Bin(op, b) => {
                        self.w(" ");
                        self.w(op.symbol());
                        self.w(" ");
                        self.canonical_expr(b);
                        self.w(")");
                    }
                    Step::Prop(k) => {
                        self.w(".");
                        self.w(k);
                    }
                    Step::IsNull(neg) => self.w(if *neg { " IS NOT NULL)" } else { " IS NULL)" }),
                }
            }
            return;
        }
        self.canonical_leaf(e);
    }

    fn canonical_leaf(&mut self, e: &Expr) {
        match &e.kind {
            ExprKind::Unary(UnaryOp::Not, x) => {
                self.w("(NOT ");
                self.canonical_expr(x);
                self.w(")");
            }
            ExprKind::Unary(op, x) => {
                self.w(if *op == UnaryOp::Neg { "(-" } else { "(+" });
                self.canonical_expr(x);
                self.w(")");
            }
            ExprKind::Chain { operands, ops } => {
                self.w("(");
                for (i, o) in operands.iter().enumerate() {
                    if i > 0 {
                        self.w(" ");
                        self.w(ops[i - 1].symbol());
                        self.w(" ");
                    }
                    self.canonical_expr(o);
                }
                self.w(")");
            }
            ExprKind::Call {
                name,
                distinct,
                args,
            } => {
                self.w(&name.to_lowercase());
                self.w("(");
                if *distinct {
                    self.w("DISTINCT ");
                }
                self.list(args, ", ", |p, e| p.canonical_expr(e));
                self.w(")");
            }
            ExprKind::Variable(v) => self.w(v),
            ExprKind::List(items) => {
                self.w("[");
                self.list(items, ", ", |p, e| p.canonical_expr(e));
                self.w("]");
            }
            ExprKind::Literal(l) => self.literal(l),
            ExprKind::Parameter(p) => {
                self.w("$");
                self.w(p);
            }
            _ => {
                // Everything else prints in its normal form; it is already unambiguous.
                self.canonical = false;
                self.expr_inner(e);
                self.canonical = true;
            }
        }
    }
}

fn param_text(name: &str) -> String {
    if !name.is_empty() && name.chars().all(|c| c.is_ascii_digit()) || plain_ident(name) {
        format!("${name}")
    } else {
        format!("$`{}`", name.replace('`', "``"))
    }
}
