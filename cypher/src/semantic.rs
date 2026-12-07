//! Semantic analysis: variable scoping and binding, clause composition, type inference for a
//! dynamically typed language, aggregation validity, parameters and three-valued null handling.
//!
//! The analysis is *catalog-free*: it does not know which labels, types or properties exist (in
//! Cypher an unknown label is not an error). Everything it reports is wrong for every possible
//! graph, which is what lets it live in this crate and run before planning. The first error found
//! is returned; each error carries a TCK-compatible [`ErrorClass`].
//!
//! # Types and null
//!
//! Cypher is dynamically typed, so the analyzer infers the *set of types an expression might
//! have* and rejects an operand only when none of its possible types is acceptable (`NOT 1`,
//! `x.prop` where `x` is an integer). `null` is a member of every type and never causes a type
//! error: `null AND 5 > 3` is valid and evaluates under three-valued logic at run time
//! (`null AND false` is `false`, `null AND true` is `null`). [`Analysis::columns`] and the
//! per-column [`Analysis::column_types`] expose what was inferred.

use std::collections::BTreeSet;

use crate::ast::*;
use crate::error::{ErrorClass, ParseError, Span, suggest};
use crate::functions::{self, FunctionSig, StaticType};
use crate::types::*;

/// Options for [`analyze`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct AnalyzeOptions {
    /// The parameter names that will be supplied. `None` skips the missing-parameter check.
    pub parameters: Option<BTreeSet<String>>,
    /// Procedures callable with `CALL`. A call to anything else is `ProcedureNotFound`.
    pub procedures: Vec<ProcedureSig>,
    /// Extra functions beyond the built-ins.
    pub functions: Vec<FunctionSig>,
}

/// A callable procedure.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ProcedureSig {
    /// Dotted name, for example `db.labels`.
    pub name: String,
    /// Declared inputs: name and type.
    pub inputs: Vec<(String, StaticType)>,
    /// Declared outputs: name and type. Empty means a void procedure.
    pub outputs: Vec<(String, StaticType)>,
}

impl ProcedureSig {
    /// Creates a procedure signature.
    pub fn new(
        name: impl Into<String>,
        inputs: Vec<(String, StaticType)>,
        outputs: Vec<(String, StaticType)>,
    ) -> Self {
        Self {
            name: name.into(),
            inputs,
            outputs,
        }
    }
}

/// What [`analyze`] learned about a valid statement.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Analysis {
    /// Result column names of the (first) query part; empty if there is no `RETURN`.
    pub columns: Vec<String>,
    /// Inferred type of each column, parallel to [`Analysis::columns`].
    pub column_types: Vec<String>,
    /// Names of the parameters the statement refers to, sorted.
    pub parameters: Vec<String>,
    /// The statement has no updating clause.
    pub read_only: bool,
    /// Some projection aggregates.
    pub aggregates: bool,
}

/// Analyzes a statement. Column names for unaliased `RETURN` items are the expression printed
/// canonically; use [`analyze_with_source`] to get the text exactly as written.
pub fn analyze(query: &Query, options: &AnalyzeOptions) -> Result<Analysis, ParseError> {
    Analyzer::new(options, None).run(query)
}

/// Like [`analyze`], with the original text so that default column names match the source.
pub fn analyze_with_source(
    query: &Query,
    source: &str,
    options: &AnalyzeOptions,
) -> Result<Analysis, ParseError> {
    Analyzer::new(options, Some(source)).run(query)
}

/// Bytes of stack the analyzer may use for recursion.
const ANALYZER_STACK_BUDGET: usize = 512 * 1024;

#[derive(Clone)]
struct Var {
    name: String,
    ty: Ty,
}

#[derive(Clone, Default)]
struct Scope {
    vars: Vec<Var>,
}

impl Scope {
    fn get(&self, name: &str) -> Option<&Var> {
        self.vars.iter().rev().find(|v| v.name == name)
    }

    fn set(&mut self, name: &str, ty: Ty) {
        if let Some(v) = self.vars.iter_mut().find(|v| v.name == name) {
            v.ty = ty;
        } else {
            self.vars.push(Var {
                name: name.to_string(),
                ty,
            });
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Aggs {
    Allowed,
    Forbidden,
}

/// How a pattern is being analyzed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PatternUse {
    Match,
    Create,
    Merge,
    /// A pattern inside an expression: it may not introduce variables.
    Predicate,
    /// A pattern comprehension or existential subquery: introduces local variables.
    Local,
}

struct Analyzer<'a> {
    opts: &'a AnalyzeOptions,
    source: Option<&'a str>,
    scope: Scope,
    params: BTreeSet<String>,
    in_agg: bool,
    aggs: Aggs,
    /// Projected expressions that `ORDER BY` may reuse as a whole (canonical text and type).
    projected: Vec<(String, Ty)>,
    read_only: bool,
    aggregates: bool,
    /// The next expression analyzed may be a bare pattern predicate.
    pattern_ok: bool,
    /// Path variables bound by the pattern currently being analyzed.
    local_paths: Vec<String>,
    stack_base: usize,
}

type R<T> = Result<T, ParseError>;

fn err(class: ErrorClass, msg: impl Into<String>, span: Span) -> ParseError {
    ParseError::semantic(class, msg, span)
}

impl<'a> Analyzer<'a> {
    fn new(opts: &'a AnalyzeOptions, source: Option<&'a str>) -> Self {
        Self {
            opts,
            source,
            scope: Scope::default(),
            params: BTreeSet::new(),
            in_agg: false,
            aggs: Aggs::Forbidden,
            projected: Vec::new(),
            read_only: true,
            aggregates: false,
            pattern_ok: false,
            local_paths: Vec::new(),
            stack_base: crate::stack::here(),
        }
    }

    fn run(mut self, q: &Query) -> R<Analysis> {
        let standalone =
            q.unions.is_empty() && q.clauses.len() == 1 && matches!(q.clauses[0], Clause::Call(_));
        let first = self.query_part(&q.clauses, standalone)?;
        if let Some(u0) = q.unions.first() {
            for u in &q.unions {
                if u.all != u0.all {
                    return Err(err(
                        ErrorClass::InvalidClauseComposition,
                        "cannot mix UNION and UNION ALL in one query",
                        u.span,
                    )
                    .with_help("use the same UNION flavour between all parts"));
                }
            }
        }
        for u in &q.unions {
            let cols = self.query_part(&u.clauses, false)?;
            let mut a = first.0.clone();
            let mut b = cols.0.clone();
            a.sort();
            b.sort();
            if a != b {
                return Err(err(
                    ErrorClass::DifferentColumnsInUnion,
                    format!(
                        "all UNION parts must return the same columns: ({}) vs ({})",
                        first.0.join(", "),
                        cols.0.join(", ")
                    ),
                    u.span,
                ));
            }
        }
        Ok(Analysis {
            columns: first.0,
            column_types: first.1,
            parameters: self.params.into_iter().collect(),
            read_only: self.read_only,
            aggregates: self.aggregates,
        })
    }

    /// Analyzes one query part in a fresh scope. Returns the result columns and their types.
    fn query_part(
        &mut self,
        clauses: &[Clause],
        standalone: bool,
    ) -> R<(Vec<String>, Vec<String>)> {
        self.scope = Scope::default();
        let mut result = (Vec::new(), Vec::new());
        let mut updating: Option<&'static str> = None;
        for c in clauses {
            match c {
                Clause::With(_) => updating = None,
                Clause::Match(_) | Clause::Unwind(_) | Clause::Call(_) if updating.is_some() => {
                    return Err(err(
                        ErrorClass::UnexpectedSyntax,
                        format!(
                            "{} cannot follow {}; a WITH clause is required between them",
                            c.name(),
                            updating.unwrap_or("an updating clause")
                        ),
                        c.span(),
                    )
                    .with_help("separate them with `WITH *`"));
                }
                c if c.is_updating() => updating = Some(c.name()),
                _ => {}
            }
            if let Some(r) = self.clause(c, standalone)? {
                result = r;
            }
        }
        Ok(result)
    }

    fn clause(&mut self, c: &Clause, standalone: bool) -> R<Option<(Vec<String>, Vec<String>)>> {
        match c {
            Clause::Match(m) => {
                self.pattern(&m.pattern.parts, PatternUse::Match, m.optional)?;
                if let Some(w) = &m.where_clause {
                    self.predicate(w, "WHERE")?;
                }
            }
            Clause::Unwind(u) => {
                self.aggs = Aggs::Forbidden;
                let t = self.infer(&u.expr)?;
                self.require(&u.expr, t, LIST, "UNWIND needs a list")?;
                self.bind_new(&u.variable, t.element())?;
            }
            Clause::Create(c) => {
                self.read_only = false;
                self.pattern(&c.pattern.parts, PatternUse::Create, false)?;
            }
            Clause::Merge(m) => {
                self.read_only = false;
                self.pattern(std::slice::from_ref(&m.pattern), PatternUse::Merge, false)?;
                for a in &m.actions {
                    self.set_items(&a.items)?;
                }
            }
            Clause::Set(s) => {
                self.read_only = false;
                self.set_items(&s.items)?;
            }
            Clause::Remove(r) => {
                self.read_only = false;
                for it in &r.items {
                    match it {
                        RemoveItem::Labels { variable, .. } => {
                            self.lookup(&variable.name, variable.span)?;
                        }
                        RemoveItem::Property(e) => {
                            self.aggs = Aggs::Forbidden;
                            self.infer(e)?;
                        }
                    }
                }
            }
            Clause::Delete(d) => {
                self.read_only = false;
                self.aggs = Aggs::Forbidden;
                for e in &d.exprs {
                    if let ExprKind::HasLabels(..) = e.kind {
                        return Err(err(
                            ErrorClass::InvalidDelete,
                            "DELETE cannot remove labels",
                            e.span,
                        )
                        .with_help("use `REMOVE n:Label` to remove a label"));
                    }
                    let t = self.infer(e)?;
                    self.require(
                        e,
                        t,
                        NODE | REL | PATH | LIST | MAP,
                        "DELETE needs a node, relationship or path",
                    )
                    .map_err(|mut x| {
                        x.class = ErrorClass::InvalidArgumentType;
                        x
                    })?;
                }
            }
            Clause::With(w) => {
                let cols = self.projection(&Proj {
                    distinct: w.distinct,
                    star: w.star,
                    items: &w.items,
                    order_by: &w.order_by,
                    skip: &w.skip,
                    limit: &w.limit,
                    where_clause: w.where_clause.as_ref(),
                    is_with: true,
                })?;
                let _ = cols;
            }
            Clause::Return(r) => {
                let cols = self.projection(&Proj {
                    distinct: r.distinct,
                    star: r.star,
                    items: &r.items,
                    order_by: &r.order_by,
                    skip: &r.skip,
                    limit: &r.limit,
                    where_clause: None,
                    is_with: false,
                })?;
                return Ok(Some(cols));
            }
            Clause::Call(call) => self.call(call, standalone)?,
        }
        Ok(None)
    }

    fn lookup(&self, name: &str, span: Span) -> R<Ty> {
        match self.scope.get(name) {
            Some(v) => Ok(v.ty),
            None => Err(self.undefined(name, span)),
        }
    }

    fn undefined(&self, name: &str, span: Span) -> ParseError {
        let mut e = err(
            ErrorClass::UndefinedVariable,
            format!("variable `{name}` is not defined"),
            span,
        );
        if let Some(s) = suggest(name, self.scope.vars.iter().map(|v| v.name.as_str())) {
            e = e.with_help(format!("did you mean `{s}`?"));
        }
        e
    }

    fn bind_new(&mut self, id: &Ident, ty: Ty) -> R<()> {
        if self.scope.get(&id.name).is_some() {
            return Err(err(
                ErrorClass::VariableAlreadyBound,
                format!("variable `{}` is already defined", id.name),
                id.span,
            ));
        }
        self.scope.set(&id.name, ty);
        Ok(())
    }

    fn require(&self, e: &Expr, t: Ty, accepted: Mask, what: &str) -> R<()> {
        if t.fits(accepted) {
            Ok(())
        } else {
            Err(err(
                ErrorClass::InvalidArgumentType,
                format!("{what}, but this expression is {}", describe(t.mask)),
                e.span,
            ))
        }
    }

    /// A boolean position (`WHERE`, quantifier predicate).
    fn predicate(&mut self, e: &Expr, what: &str) -> R<()> {
        self.aggs = Aggs::Forbidden;
        self.pattern_ok = true;
        let t = self.infer(e)?;
        self.require(e, t, BOOL, &format!("{what} needs a Boolean"))
    }

    fn set_items(&mut self, items: &[SetItem]) -> R<()> {
        self.aggs = Aggs::Forbidden;
        for it in items {
            match it {
                SetItem::Property { target, value } => {
                    self.infer(target)?;
                    self.infer(value)?;
                }
                SetItem::Map {
                    variable, value, ..
                } => {
                    self.lookup(&variable.name, variable.span)?;
                    let t = self.infer(value)?;
                    self.require(value, t, MAP | NODE | REL, "SET needs a map")?;
                }
                SetItem::Labels { variable, .. } => {
                    self.lookup(&variable.name, variable.span)?;
                }
            }
        }
        Ok(())
    }

    fn pattern(&mut self, parts: &[PatternPart], usage: PatternUse, optional: bool) -> R<()> {
        let mut seen_rels: Vec<String> = Vec::new();
        let nullable = |t: Ty| if optional { t.nullable() } else { t };
        // MATCH binds everything first, so property maps may refer to any variable of the
        // pattern. CREATE and MERGE bind progressively.
        let progressive = matches!(usage, PatternUse::Create | PatternUse::Merge);
        for part in parts {
            self.local_paths.clear();
            if let Some(p) = &part.variable {
                if self.scope.get(&p.name).is_some() {
                    return Err(err(
                        ErrorClass::VariableAlreadyBound,
                        format!("path variable `{}` is already defined", p.name),
                        p.span,
                    ));
                }
                if usage == PatternUse::Predicate {
                    return Err(self.undefined(&p.name, p.span));
                }
                self.scope.set(&p.name, nullable(Ty::of(PATH)));
                self.local_paths.push(p.name.clone());
            }
            self.node(&part.start, part.steps.is_empty(), usage, optional)?;
            if progressive {
                self.node_props(&part.start)?;
            }
            for (rel, node) in &part.steps {
                self.rel(rel, usage, &mut seen_rels, optional)?;
                if progressive {
                    self.rel_props(rel)?;
                }
                self.node(node, false, usage, optional)?;
                if progressive {
                    self.node_props(node)?;
                }
            }
        }
        if !progressive {
            for part in parts {
                self.node_props(&part.start)?;
                for (rel, node) in &part.steps {
                    self.rel_props(rel)?;
                    self.node_props(node)?;
                }
            }
        }
        Ok(())
    }

    fn node_props(&mut self, n: &NodePattern) -> R<()> {
        self.aggs = Aggs::Forbidden;
        for (_, e) in &n.properties {
            self.infer(e)?;
        }
        Ok(())
    }

    fn rel_props(&mut self, r: &RelPattern) -> R<()> {
        self.aggs = Aggs::Forbidden;
        for (_, e) in &r.properties {
            self.infer(e)?;
        }
        Ok(())
    }

    fn node(&mut self, n: &NodePattern, alone: bool, usage: PatternUse, optional: bool) -> R<()> {
        if let Some(p) = &n.param_properties
            && usage != PatternUse::Create
        {
            return Err(err(
                ErrorClass::InvalidParameterUse,
                "a parameter cannot be used as the property map of a pattern here",
                p.span,
            )
            .with_help("write the properties as a literal map `{key: $value}`"));
        }
        if let Some(p) = &n.param_properties {
            self.note_param(&p.name, p.span)?;
        }
        let Some(v) = &n.variable else { return Ok(()) };
        match self.scope.get(&v.name).cloned() {
            Some(existing) => {
                if usage == PatternUse::Predicate || usage == PatternUse::Local {
                    // Reuse of an outer variable is the point of a predicate / subquery.
                }
                if !existing.ty.fits(NODE) {
                    return Err(err(
                        if existing.ty.mask & !NULL == PATH && self.local_paths.contains(&v.name) {
                            ErrorClass::VariableAlreadyBound
                        } else {
                            ErrorClass::VariableTypeConflict
                        },
                        format!(
                            "variable `{}` is {} here but is used as a node",
                            v.name,
                            describe(existing.ty.mask)
                        ),
                        v.span,
                    ));
                }
                if matches!(usage, PatternUse::Create | PatternUse::Merge)
                    && (alone
                        || !n.labels.is_empty()
                        || n.has_properties
                        || n.param_properties.is_some())
                {
                    return Err(err(
                        ErrorClass::VariableAlreadyBound,
                        format!("variable `{}` is already defined", v.name),
                        v.span,
                    )
                    .with_help(
                        "a bound node can only be reused as the end of a relationship, \
                         without labels or properties",
                    ));
                }
            }
            None => {
                if usage == PatternUse::Predicate {
                    return Err(self.undefined(&v.name, v.span).with_help(
                        "a pattern used as a predicate cannot introduce new variables",
                    ));
                }
                let ty = Ty::of(NODE);
                self.scope
                    .set(&v.name, if optional { ty.nullable() } else { ty });
            }
        }
        Ok(())
    }

    fn rel(
        &mut self,
        r: &RelPattern,
        usage: PatternUse,
        seen: &mut Vec<String>,
        optional: bool,
    ) -> R<()> {
        if let Some(p) = &r.param_properties {
            if usage != PatternUse::Create {
                return Err(err(
                    ErrorClass::InvalidParameterUse,
                    "a parameter cannot be used as the property map of a pattern here",
                    p.span,
                )
                .with_help("write the properties as a literal map `{key: $value}`"));
            }
            self.note_param(&p.name, p.span)?;
        }
        if matches!(usage, PatternUse::Create | PatternUse::Merge)
            && let Some(v) = &r.variable
            && self.scope.get(&v.name).is_some()
        {
            return Err(err(
                ErrorClass::VariableAlreadyBound,
                format!("variable `{}` is already defined", v.name),
                v.span,
            ));
        }
        if matches!(usage, PatternUse::Create | PatternUse::Merge) {
            if r.length.is_some() {
                return Err(err(
                    ErrorClass::CreatingVarLength,
                    "variable-length relationships cannot be created",
                    r.span,
                ));
            }
            if r.types.len() != 1 {
                return Err(err(
                    ErrorClass::NoSingleRelationshipType,
                    if r.types.is_empty() {
                        "a created relationship needs exactly one type"
                    } else {
                        "a created relationship cannot have several types"
                    },
                    r.span,
                )
                .with_help("write `[:TYPE]`"));
            }
            if usage == PatternUse::Create
                && matches!(r.direction, Direction::Undirected | Direction::Both)
            {
                return Err(err(
                    ErrorClass::RequiresDirectedRelationship,
                    "a created relationship must have a direction",
                    r.span,
                )
                .with_help("use `-->` or `<--`"));
            }
        }
        if let Some(l) = &r.length
            && let (Some(a), Some(b)) = (l.min, l.max)
            && a > b
        {
            // `*3..1` matches nothing; valid but suspicious, so not an error.
        }
        let Some(v) = &r.variable else { return Ok(()) };
        let var_len = r.length.is_some();
        let want = if var_len {
            Ty::list_of(REL)
        } else {
            Ty::of(REL)
        };
        if seen.contains(&v.name) {
            return Err(err(
                if matches!(usage, PatternUse::Create | PatternUse::Merge) {
                    ErrorClass::VariableAlreadyBound
                } else {
                    ErrorClass::RelationshipUniquenessViolation
                },
                format!(
                    "relationship variable `{}` is used twice in one pattern",
                    v.name
                ),
                v.span,
            ));
        }
        seen.push(v.name.clone());
        match self.scope.get(&v.name).cloned() {
            Some(existing) => {
                if matches!(usage, PatternUse::Create | PatternUse::Merge) {
                    return Err(err(
                        ErrorClass::VariableAlreadyBound,
                        format!("variable `{}` is already defined", v.name),
                        v.span,
                    ));
                }
                let ok = if var_len {
                    existing.ty.fits(LIST)
                } else {
                    existing.ty.fits(REL)
                };
                if !ok {
                    return Err(err(
                        if existing.ty.mask & !NULL == PATH && self.local_paths.contains(&v.name) {
                            ErrorClass::VariableAlreadyBound
                        } else {
                            ErrorClass::VariableTypeConflict
                        },
                        format!(
                            "variable `{}` is {} here but is used as a relationship",
                            v.name,
                            describe(existing.ty.mask)
                        ),
                        v.span,
                    ));
                }
            }
            None => {
                if usage == PatternUse::Predicate {
                    return Err(self.undefined(&v.name, v.span).with_help(
                        "a pattern used as a predicate cannot introduce new variables",
                    ));
                }
                self.scope
                    .set(&v.name, if optional { want.nullable() } else { want });
            }
        }
        Ok(())
    }

    fn item_name(&self, it: &ReturnItem) -> String {
        if let Some(a) = &it.alias {
            return a.name.clone();
        }
        if let ExprKind::Variable(v) = &it.expr.kind {
            return v.clone();
        }
        match self.source {
            Some(src) if !it.expr.span.slice(src).is_empty() => it.expr.span.slice(src).to_string(),
            _ => crate::printer::expr_to_cypher(&it.expr),
        }
    }

    fn projection(&mut self, p: &Proj<'_>) -> R<(Vec<String>, Vec<String>)> {
        let old = self.scope.clone();
        // `*` brings every variable in scope.
        if p.star && old.vars.is_empty() && !p.is_with {
            let span = p.items.first().map_or(Span::default(), |i| i.span);
            return Err(err(
                ErrorClass::NoVariablesInScope,
                "`*` needs at least one variable in scope",
                span,
            ));
        }
        let mut out: Vec<(String, Ty)> = Vec::new();
        let mut agg_flags = Vec::new();
        let mut alias_error: Option<ParseError> = None;
        if p.star {
            // `*` expands to the variables in scope in alphabetical order (as the TCK expects).
            let mut vars: Vec<_> = old.vars.iter().collect();
            vars.sort_by(|a, b| a.name.cmp(&b.name));
            for v in vars {
                out.push((v.name.clone(), v.ty));
                agg_flags.push(false);
            }
        }
        self.aggs = Aggs::Allowed;
        for it in p.items {
            let has_agg = self.contains_aggregate(&it.expr);
            self.aggs = Aggs::Allowed;
            let ty = self.infer(&it.expr)?;
            if p.is_with
                && it.alias.is_none()
                && !matches!(it.expr.kind, ExprKind::Variable(_))
                && alias_error.is_none()
            {
                alias_error = Some(
                    err(
                        ErrorClass::NoExpressionAlias,
                        "a WITH item that is not a variable needs an alias",
                        it.expr.span,
                    )
                    .with_help("add `AS name`"),
                );
            }
            let name = self.item_name(it);
            if let Some((_, _)) = out.iter().find(|(n, _)| *n == name)
                && !(p.star && matches!(&it.expr.kind, ExprKind::Variable(v) if *v == name))
            {
                return Err(err(
                    ErrorClass::ColumnNameConflict,
                    format!("column `{name}` is defined more than once"),
                    it.span,
                ));
            }
            if out.iter().all(|(n, _)| *n != name) {
                out.push((name, ty));
                agg_flags.push(has_agg);
            }
        }
        let aggregating = agg_flags.iter().any(|a| *a);
        if aggregating {
            self.aggregates = true;
            // Grouping keys are the non-aggregating items.
            let keys: Vec<&Expr> = p
                .items
                .iter()
                .filter(|it| !self.contains_aggregate(&it.expr))
                .map(|it| &it.expr)
                .collect();
            let mut plain: Vec<String> = old
                .vars
                .iter()
                .filter(|_| p.star)
                .map(|v| v.name.clone())
                .collect();
            for it in p.items {
                if !self.contains_aggregate(&it.expr)
                    && let ExprKind::Variable(v) = &it.expr.kind
                {
                    plain.push(v.clone());
                }
            }
            for it in p.items {
                if self.contains_aggregate(&it.expr) {
                    self.check_grouping(&it.expr, &keys, &plain, &mut Vec::new())?;
                }
            }
        }

        // SKIP / LIMIT: constants.
        self.aggs = Aggs::Forbidden;
        for (e, what) in [(p.skip, "SKIP"), (p.limit, "LIMIT")] {
            if let Some(e) = e {
                self.constant_integer(e, what)?;
            }
        }

        // The scope after the projection.
        let mut new_scope = Scope::default();
        for (n, t) in &out {
            new_scope.set(n, *t);
        }
        // ORDER BY and WHERE.
        let restricted = p.distinct || aggregating;
        let mut inner = if restricted {
            new_scope.clone()
        } else {
            let mut s = old.clone();
            for (n, t) in &out {
                s.set(n, *t);
            }
            s
        };
        if !p.order_by.is_empty() {
            let saved = std::mem::replace(&mut self.scope, std::mem::take(&mut inner));
            self.projected = if restricted {
                p.items
                    .iter()
                    .zip(out.iter().skip(usize::from(p.star) * old.vars.len()))
                    .map(|(it, (_, t))| (it.expr.to_string(), *t))
                    .collect()
            } else {
                Vec::new()
            };
            for s in p.order_by {
                self.aggs = if aggregating {
                    Aggs::Allowed
                } else {
                    Aggs::Forbidden
                };
                let res = self.infer(&s.expr);
                if let Err(mut e) = res {
                    if !aggregating && e.class == ErrorClass::InvalidAggregation {
                        e.message = "aggregate functions cannot be used in ORDER BY of a non-aggregating projection".into();
                    }
                    self.scope = saved;
                    self.projected.clear();
                    return Err(e);
                }
                if aggregating && self.contains_aggregate(&s.expr) {
                    let keys: Vec<&Expr> = p
                        .items
                        .iter()
                        .filter(|it| !self.contains_aggregate(&it.expr))
                        .map(|it| &it.expr)
                        .collect();
                    let mut plain: Vec<String> = out.iter().map(|(n, _)| n.clone()).collect();
                    plain.dedup();
                    if let Err(e) = self.check_grouping(&s.expr, &keys, &plain, &mut Vec::new()) {
                        self.scope = saved;
                        self.projected.clear();
                        return Err(e);
                    }
                }
            }
            inner = std::mem::replace(&mut self.scope, saved);
            self.projected.clear();
        }
        if let Some(w) = p.where_clause {
            let saved = std::mem::replace(&mut self.scope, inner);
            self.projected = if restricted {
                p.items
                    .iter()
                    .zip(out.iter().skip(usize::from(p.star) * old.vars.len()))
                    .map(|(it, (_, t))| (it.expr.to_string(), *t))
                    .collect()
            } else {
                Vec::new()
            };
            let r = self.predicate(w, "WHERE");
            self.projected.clear();
            self.scope = saved;
            r?;
        }
        if let Some(e) = alias_error {
            return Err(e);
        }
        self.scope = new_scope;
        let names = out.iter().map(|(n, _)| n.clone()).collect();
        let types = out.iter().map(|(_, t)| describe(t.mask)).collect();
        Ok((names, types))
    }

    /// `SKIP` / `LIMIT`: a constant non-negative integer.
    fn constant_integer(&mut self, e: &Expr, what: &str) -> R<()> {
        // Variables are not allowed at all: the clause is evaluated before any row exists.
        let mut bad_var: Option<Span> = None;
        find_variable(e, &mut bad_var);
        if let Some(sp) = bad_var {
            return Err(err(
                ErrorClass::NonConstantExpression,
                format!("{what} must be a constant expression, not depend on variables"),
                sp,
            ));
        }
        if let ExprKind::Unary(UnaryOp::Neg, inner) = &e.kind
            && matches!(inner.kind, ExprKind::Literal(Literal::Int(_)))
        {
            return Err(err(
                ErrorClass::NegativeIntegerArgument,
                format!("{what} must not be negative"),
                e.span,
            ));
        }
        if let ExprKind::Literal(Literal::Int(i)) = e.kind
            && i < 0
        {
            return Err(err(
                ErrorClass::NegativeIntegerArgument,
                format!("{what} must not be negative"),
                e.span,
            ));
        }
        let saved = std::mem::take(&mut self.scope);
        let t = self.infer(e);
        self.scope = saved;
        let t = t?;
        self.require(e, t, INT, &format!("{what} needs an integer"))
    }

    fn is_aggregate_fn(&self, name: &str) -> bool {
        if let Some(f) = self
            .opts
            .functions
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(name))
        {
            return f.aggregate;
        }
        functions::lookup(name).is_some_and(|s| s.aggregate)
    }

    fn contains_aggregate(&self, e: &Expr) -> bool {
        find_node(e, &mut |n| match &n.kind {
            ExprKind::CountStar => true,
            ExprKind::Call { name, .. } => self.is_aggregate_fn(name),
            _ => false,
        })
        .is_some()
    }

    /// The non-aggregating part of an aggregating expression may only mention grouping keys.
    fn check_grouping(
        &self,
        e: &Expr,
        keys: &[&Expr],
        plain: &[String],
        locals: &mut Vec<String>,
    ) -> R<()> {
        if crate::stack::used(self.stack_base) > ANALYZER_STACK_BUDGET {
            return Err(err(
                ErrorClass::UnexpectedSyntax,
                "the expression is too deeply nested to analyze",
                e.span,
            ));
        }
        match &e.kind {
            ExprKind::CountStar => return Ok(()),
            ExprKind::Call { name, .. } if self.is_aggregate_fn(name) => return Ok(()),
            ExprKind::Variable(v) => {
                if locals.contains(v) || plain.contains(v) {
                    return Ok(());
                }
                return Err(self.ambiguous(e));
            }
            ExprKind::Property(..) => {
                let text = e.to_string();
                if keys.iter().any(|k| k.to_string() == text) {
                    return Ok(());
                }
            }
            ExprKind::ListComprehension { variable, .. }
            | ExprKind::Quantified { variable, .. } => {
                locals.push(variable.name.clone());
            }
            ExprKind::Reduce {
                accumulator,
                variable,
                ..
            } => {
                locals.push(accumulator.name.clone());
                locals.push(variable.name.clone());
            }
            _ => {}
        }
        let mut res = Ok(());
        e.for_each_child(&mut |c| {
            if res.is_ok() {
                res = self.check_grouping(c, keys, plain, locals);
            }
        });
        res
    }

    fn ambiguous(&self, e: &Expr) -> ParseError {
        err(
            ErrorClass::AmbiguousAggregationExpression,
            "an expression with an aggregate may only use variables that are also returned on \
             their own",
            e.span,
        )
        .with_help("return the variable as a separate item, or aggregate it")
    }

    fn call(&mut self, c: &CallClause, standalone: bool) -> R<()> {
        let sig = self
            .opts
            .procedures
            .iter()
            .find(|p| p.name == c.procedure)
            .cloned();
        let Some(sig) = sig else {
            let mut e = err(
                ErrorClass::ProcedureNotFound,
                format!("there is no procedure `{}`", c.procedure),
                c.name_span,
            );
            if let Some(s) = suggest(
                &c.procedure,
                self.opts.procedures.iter().map(|p| p.name.as_str()),
            ) {
                e = e.with_help(format!("did you mean `{s}`?"));
            }
            return Err(e);
        };
        match &c.args {
            Some(args) => {
                if args.len() != sig.inputs.len() {
                    return Err(err(
                        ErrorClass::InvalidNumberOfArguments,
                        format!(
                            "`{}` takes {} argument(s) but {} were given",
                            sig.name,
                            sig.inputs.len(),
                            args.len()
                        ),
                        c.span,
                    ));
                }
                self.aggs = Aggs::Forbidden;
                for (a, (_, ty)) in args.iter().zip(&sig.inputs) {
                    let t = self.infer(a)?;
                    let accepted = if ty.mask() == FLOAT { NUM } else { ty.mask() };
                    self.require(a, t, accepted, &format!("`{}` expects {:?}", sig.name, ty))?;
                }
            }
            None => {
                if !standalone || c.yield_clause.is_some() {
                    return Err(err(
                        ErrorClass::InvalidArgumentPassingMode,
                        "implicit arguments (`CALL proc` without parentheses) are only allowed \
                         for a standalone call without YIELD",
                        c.span,
                    )
                    .with_help("pass the arguments explicitly: `CALL proc(arg, ...)`"));
                }
                if let Some(supplied) = &self.opts.parameters {
                    for (name, _) in &sig.inputs {
                        if !supplied.contains(name) {
                            return Err(err(
                                ErrorClass::MissingParameter,
                                format!("parameter `${name}` is required by `{}`", sig.name),
                                c.span,
                            ));
                        }
                    }
                }
                for (name, _) in &sig.inputs {
                    self.params.insert(name.clone());
                }
            }
        }
        if let Some(y) = &c.yield_clause {
            if y.star && !standalone {
                return Err(ParseError::syntax(
                    "`YIELD *` is only allowed in a standalone call",
                    y.span,
                ));
            }
            let mut bound: Vec<String> = Vec::new();
            for it in &y.items {
                let Some((_, ty)) = sig.outputs.iter().find(|(n, _)| *n == it.field.name) else {
                    return Err(err(
                        ErrorClass::UndefinedVariable,
                        format!("`{}` has no output field `{}`", sig.name, it.field.name),
                        it.field.span,
                    ));
                };
                let id = it.alias.as_ref().unwrap_or(&it.field);
                if bound.contains(&id.name) {
                    return Err(err(
                        ErrorClass::VariableAlreadyBound,
                        format!("variable `{}` is yielded twice", id.name),
                        id.span,
                    ));
                }
                bound.push(id.name.clone());
                if !standalone {
                    self.bind_new(id, Ty::of(ty.mask()).nullable())?;
                }
            }
            if y.star && standalone {
                // columns come from the procedure signature
            }
            if let Some(w) = &y.where_clause {
                self.predicate(w, "WHERE")?;
            }
        }
        Ok(())
    }

    fn note_param(&mut self, name: &str, span: Span) -> R<()> {
        self.params.insert(name.to_string());
        if let Some(supplied) = &self.opts.parameters
            && !supplied.contains(name)
        {
            return Err(err(
                ErrorClass::MissingParameter,
                format!("parameter `${name}` was not supplied"),
                span,
            ));
        }
        Ok(())
    }

    /// Infers the type of `e`. This is a thin dispatcher: the larger arms live in their own
    /// functions so that recursion through nested expressions uses little stack per level.
    fn infer(&mut self, e: &Expr) -> R<Ty> {
        let pattern_ok = std::mem::take(&mut self.pattern_ok);
        if crate::stack::used(self.stack_base) > ANALYZER_STACK_BUDGET {
            return Err(err(
                ErrorClass::UnexpectedSyntax,
                "the expression is too deeply nested to analyze",
                e.span,
            ));
        }
        if !self.projected.is_empty() {
            let text = e.to_string();
            if let Some((_, t)) = self.projected.iter().find(|(s, _)| *s == text) {
                return Ok(*t);
            }
        }
        match &e.kind {
            ExprKind::Literal(l) => Ok(match l {
                Literal::Null => Ty::of(NULL),
                Literal::Bool(_) => Ty::of(BOOL),
                Literal::Int(_) => Ty::of(INT),
                Literal::Float(_) => Ty::of(FLOAT),
                Literal::String(_) => Ty::of(STR),
            }),
            ExprKind::Variable(v) => self.lookup(v, e.span),
            ExprKind::Parameter(p) => {
                self.note_param(p, e.span)?;
                Ok(Ty::ANY)
            }
            ExprKind::Property(b, k) => self.infer_property(b, k),
            ExprKind::List(items) => self.infer_list(items),
            ExprKind::Map(entries) => {
                for (_, v) in entries {
                    self.infer(v)?;
                }
                Ok(Ty::of(MAP))
            }
            ExprKind::Index(b, i) => {
                // Indexing a non-list or with a non-integer is a *run-time* error in openCypher.
                let bt = self.infer(b)?;
                self.infer(i)?;
                Ok(if bt.mask & !NULL == LIST {
                    bt.element()
                } else {
                    Ty::ANY
                })
            }
            ExprKind::Slice { expr, from, to } => {
                let t = self.infer(expr)?;
                for b in [from, to].into_iter().flatten() {
                    self.infer(b)?;
                }
                Ok(if t.mask & !NULL == LIST { t } else { Ty::ANY })
            }
            ExprKind::Unary(op, x) => self.infer_unary(*op, x),
            ExprKind::Binary(..) => self.infer_binary_spine(e),
            ExprKind::Chain { operands, .. } => {
                for o in operands {
                    self.infer(o)?;
                }
                Ok(Ty::of(BOOL | NULL))
            }
            ExprKind::IsNull { expr, .. } => {
                self.infer(expr)?;
                Ok(Ty::of(BOOL))
            }
            ExprKind::HasLabels(x, _) => {
                let t = self.infer(x)?;
                self.require(x, t, NODE | REL, "a label test needs a node")?;
                Ok(Ty::of(BOOL | NULL))
            }
            ExprKind::CountStar => self.aggregate_scope(e, &[], false, Ty::of(INT)),
            ExprKind::Call {
                name,
                distinct,
                args,
            } => self.call_expr(e, name, *distinct, args),
            ExprKind::Case {
                operand,
                whens,
                otherwise,
            } => self.infer_case(operand.as_deref(), whens, otherwise.as_deref()),
            ExprKind::ListComprehension {
                variable,
                list,
                filter,
                map,
            } => self.infer_list_comprehension(variable, list, filter.as_deref(), map.as_deref()),
            ExprKind::PatternComprehension {
                pattern,
                filter,
                map,
            } => self.infer_pattern_comprehension(pattern, filter.as_deref(), map),
            ExprKind::Quantified {
                variable,
                list,
                predicate,
                ..
            } => self.infer_quantified(variable, list, predicate.as_deref()),
            ExprKind::Reduce {
                accumulator,
                init,
                variable,
                list,
                body,
            } => self.infer_reduce(accumulator, init, variable, list, body),
            ExprKind::PatternPredicate(p) => self.infer_pattern_predicate(e, p, pattern_ok),
            ExprKind::Exists(body) => self.infer_exists(body),
        }
    }

    fn infer_property(&mut self, b: &Expr, k: &Ident) -> R<Ty> {
        let t = self.infer(b)?;
        if !t.fits(HAS_PROPS) {
            return Err(err(
                ErrorClass::InvalidArgumentType,
                format!(
                    "cannot read property `{}` of {}; only maps, nodes, relationships, \
                     temporal values and points have properties",
                    k.name,
                    describe(t.mask)
                ),
                b.span,
            ));
        }
        Ok(Ty::ANY)
    }

    fn infer_list(&mut self, items: &[Expr]) -> R<Ty> {
        let mut elem = 0;
        for it in items {
            elem |= self.infer(it)?.mask;
        }
        Ok(Ty::list_of(if elem == 0 { NULL } else { elem }))
    }

    fn infer_unary(&mut self, op: UnaryOp, x: &Expr) -> R<Ty> {
        self.pattern_ok = op == UnaryOp::Not;
        let t = self.infer(x)?;
        match op {
            UnaryOp::Not => {
                self.require(x, t, BOOL, "NOT needs a Boolean")?;
                Ok(Ty::of(BOOL | NULL))
            }
            UnaryOp::Neg | UnaryOp::Pos => {
                self.require(x, t, NUM | TEMPORAL, "unary +/- needs a number")?;
                Ok(t)
            }
        }
    }

    /// Binary operators associate to the left, so `a + b + c + ...` is a deep left spine. It is
    /// analyzed iteratively, bottom-up, so long chains cost no recursion.
    fn infer_binary_spine(&mut self, e: &Expr) -> R<Ty> {
        let mut spine: Vec<(BinaryOp, &Expr, &Expr)> = Vec::new();
        let mut cur = e;
        while let ExprKind::Binary(op, a, b) = &cur.kind {
            // With projected expressions active every node must be matched on its own, which
            // only the recursive path does.
            if !self.projected.is_empty() && !std::ptr::eq(cur, e) {
                break;
            }
            spine.push((*op, a, b));
            cur = a;
        }
        let logic = |op: BinaryOp| matches!(op, BinaryOp::And | BinaryOp::Or | BinaryOp::Xor);
        self.pattern_ok = spine.last().is_some_and(|(op, ..)| logic(*op));
        let mut at = self.infer(cur)?;
        for (op, a, b) in spine.iter().rev() {
            self.pattern_ok = logic(*op);
            let bt = self.infer(b)?;
            at = self.binary_ty(*op, a, at, b, bt)?;
        }
        Ok(at)
    }

    fn infer_case(
        &mut self,
        operand: Option<&Expr>,
        whens: &[(Expr, Expr)],
        otherwise: Option<&Expr>,
    ) -> R<Ty> {
        if let Some(o) = operand {
            self.infer(o)?;
        }
        let mut result: Option<Ty> = None;
        for (c, r) in whens {
            self.pattern_ok = operand.is_none();
            let ct = self.infer(c)?;
            if operand.is_none() {
                self.require(c, ct, BOOL, "CASE WHEN needs a Boolean")?;
            }
            let rt = self.infer(r)?;
            result = Some(result.map_or(rt, |x| x.union(rt)));
        }
        let mut ty = result.unwrap_or(Ty::of(NULL));
        match otherwise {
            Some(o) => ty = ty.union(self.infer(o)?),
            None => ty = ty.nullable(),
        }
        Ok(ty)
    }

    fn infer_list_comprehension(
        &mut self,
        variable: &Ident,
        list: &Expr,
        filter: Option<&Expr>,
        map: Option<&Expr>,
    ) -> R<Ty> {
        let lt = self.infer(list)?;
        self.require(list, lt, LIST, "a list comprehension needs a list")?;
        let saved = self.scope.clone();
        let outer_aggs = std::mem::replace(&mut self.aggs, Aggs::Forbidden);
        self.scope.set(&variable.name, lt.element());
        let r = self.comprehension_body(filter, map, lt.element().mask);
        self.scope = saved;
        self.aggs = outer_aggs;
        r
    }

    fn comprehension_body(
        &mut self,
        filter: Option<&Expr>,
        map: Option<&Expr>,
        elem: Mask,
    ) -> R<Ty> {
        if let Some(f) = filter {
            self.pattern_ok = true;
            let ft = self.infer(f)?;
            self.require(f, ft, BOOL, "a comprehension filter needs a Boolean")?;
        }
        Ok(match map {
            Some(m) => Ty::list_of(self.infer(m)?.mask),
            None => Ty::list_of(elem),
        })
    }

    fn infer_pattern_comprehension(
        &mut self,
        pattern: &PatternPart,
        filter: Option<&Expr>,
        map: &Expr,
    ) -> R<Ty> {
        let saved = self.scope.clone();
        let outer_aggs = std::mem::replace(&mut self.aggs, Aggs::Forbidden);
        let r = self
            .pattern(std::slice::from_ref(pattern), PatternUse::Local, false)
            .and_then(|()| self.comprehension_body(filter, Some(map), ANY));
        self.scope = saved;
        self.aggs = outer_aggs;
        r
    }

    fn infer_quantified(
        &mut self,
        variable: &Ident,
        list: &Expr,
        predicate: Option<&Expr>,
    ) -> R<Ty> {
        let lt = self.infer(list)?;
        self.require(list, lt, LIST, "a quantifier needs a list")?;
        let saved = self.scope.clone();
        let outer_aggs = std::mem::replace(&mut self.aggs, Aggs::Forbidden);
        self.scope.set(&variable.name, lt.element());
        let r = (|| -> R<()> {
            if let Some(p) = predicate {
                self.pattern_ok = true;
                let pt = self.infer(p)?;
                self.require(p, pt, BOOL, "a quantifier predicate needs a Boolean")?;
            }
            Ok(())
        })();
        self.scope = saved;
        self.aggs = outer_aggs;
        r?;
        Ok(Ty::of(BOOL | NULL))
    }

    fn infer_reduce(
        &mut self,
        accumulator: &Ident,
        init: &Expr,
        variable: &Ident,
        list: &Expr,
        body: &Expr,
    ) -> R<Ty> {
        let it = self.infer(init)?;
        let lt = self.infer(list)?;
        self.require(list, lt, LIST, "reduce needs a list")?;
        let saved = self.scope.clone();
        let outer_aggs = std::mem::replace(&mut self.aggs, Aggs::Forbidden);
        self.scope.set(&accumulator.name, Ty::ANY);
        self.scope.set(&variable.name, lt.element());
        let r = self.infer(body);
        self.scope = saved;
        self.aggs = outer_aggs;
        Ok(it.union(r?))
    }

    fn infer_pattern_predicate(&mut self, e: &Expr, p: &PatternPart, pattern_ok: bool) -> R<Ty> {
        if p.mode.is_none() && !pattern_ok {
            return Err(ParseError::syntax(
                "a pattern expression can only be used as a predicate",
                e.span,
            )
            .with_help("use a pattern comprehension to get values: `[(a)-->(b) | b]`"));
        }
        let saved = self.scope.clone();
        let r = self.pattern(std::slice::from_ref(p), PatternUse::Predicate, false);
        self.scope = saved;
        r?;
        Ok(Ty::of(BOOL | LIST | PATH))
    }

    fn infer_exists(&mut self, body: &ExistsBody) -> R<Ty> {
        let saved = self.scope.clone();
        let saved_aggs = self.aggs;
        let saved_ro = self.read_only;
        let r = self.exists_body(body);
        self.scope = saved;
        self.aggs = saved_aggs;
        self.read_only = saved_ro;
        r?;
        Ok(Ty::of(BOOL))
    }

    fn exists_body(&mut self, body: &ExistsBody) -> R<()> {
        match body {
            ExistsBody::Pattern {
                pattern,
                where_clause,
            } => {
                self.pattern(&pattern.parts, PatternUse::Local, false)?;
                if let Some(w) = where_clause {
                    self.predicate(w, "WHERE")?;
                }
            }
            ExistsBody::Query(q) => {
                for c in &q.clauses {
                    if c.is_updating() {
                        return Err(err(
                            ErrorClass::InvalidClauseComposition,
                            format!("{} is not allowed in an EXISTS subquery", c.name()),
                            c.span(),
                        ));
                    }
                    self.clause(c, false)?;
                }
            }
        }
        Ok(())
    }

    fn binary_ty(&mut self, op: BinaryOp, a: &Expr, at: Ty, b: &Expr, bt: Ty) -> R<Ty> {
        let nb = Ty::of(BOOL | NULL);
        match op {
            BinaryOp::And | BinaryOp::Or | BinaryOp::Xor => {
                let what = format!("{} needs Boolean operands", op.symbol());
                self.require(a, at, BOOL, &what)?;
                self.require(b, bt, BOOL, &what)?;
                Ok(nb)
            }
            BinaryOp::In => {
                self.require(b, bt, LIST, "the right side of IN must be a list")?;
                Ok(nb)
            }
            BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::StartsWith
            | BinaryOp::EndsWith
            | BinaryOp::Contains
            | BinaryOp::RegexMatch => Ok(nb),
            BinaryOp::Add => {
                // Numbers add, strings and lists concatenate, temporal values shift.
                let m = (at.mask | bt.mask) & !NULL;
                let mut r = 0;
                let mut elem = 0;
                if m & LIST != 0 {
                    r |= LIST;
                    elem = at.element().mask
                        | bt.element().mask
                        | if at.mask & LIST == 0 { at.mask } else { 0 }
                        | if bt.mask & LIST == 0 { bt.mask } else { 0 };
                }
                if m & STR != 0 {
                    r |= STR;
                }
                if m & (NUM | TEMPORAL) != 0 {
                    r |= self.arith_result(at, bt);
                }
                if r == 0 {
                    r = ANY;
                }
                Ok(Ty {
                    mask: r | NULL,
                    elem: if elem == 0 { ANY } else { elem },
                })
            }
            BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod | BinaryOp::Pow => {
                let what = format!("`{}` needs numeric operands", op.symbol());
                self.require(a, at, NUM | TEMPORAL, &what)?;
                self.require(b, bt, NUM | TEMPORAL, &what)?;
                if op == BinaryOp::Pow {
                    return Ok(Ty::of(FLOAT | NULL));
                }
                if op == BinaryOp::Mod {
                    self.require(a, at, NUM, &what)?;
                    self.require(b, bt, NUM, &what)?;
                }
                Ok(Ty::of(self.arith_result(at, bt) | NULL))
            }
        }
    }

    fn arith_result(&self, a: Ty, b: Ty) -> Mask {
        let am = a.mask & !NULL;
        let bm = b.mask & !NULL;
        if am == INT && bm == INT {
            INT
        } else if am & TEMPORAL != 0 || bm & TEMPORAL != 0 {
            NUM | TEMPORAL
        } else if (am | bm) & FLOAT != 0
            && am & !NUM == 0
            && bm & !NUM == 0
            && (am == FLOAT || bm == FLOAT)
        {
            FLOAT
        } else {
            NUM
        }
    }

    fn aggregate_scope(&mut self, e: &Expr, args: &[Expr], volatile_check: bool, ret: Ty) -> R<Ty> {
        if self.aggs == Aggs::Forbidden {
            return Err(err(
                ErrorClass::InvalidAggregation,
                "aggregate functions are not allowed here",
                e.span,
            )
            .with_help("aggregates can only be used in RETURN and WITH"));
        }
        if self.in_agg {
            return Err(err(
                ErrorClass::NestedAggregation,
                "aggregate functions cannot be nested",
                e.span,
            ));
        }
        self.in_agg = true;
        let mut result = Ok(());
        for a in args {
            if let Err(x) = self.infer(a) {
                result = Err(x);
                break;
            }
            if volatile_check && let Some(sp) = find_volatile(a) {
                result = Err(err(
                    ErrorClass::NonConstantExpression,
                    "a non-deterministic function cannot be aggregated",
                    sp,
                ));
                break;
            }
        }
        self.in_agg = false;
        result?;
        Ok(ret)
    }

    fn call_expr(&mut self, e: &Expr, name: &str, distinct: bool, args: &[Expr]) -> R<Ty> {
        let _ = distinct;
        let user = self
            .opts
            .functions
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(name))
            .cloned();
        let (min, max, masks, ret, aggregate, label): (
            usize,
            Option<usize>,
            Vec<Mask>,
            Ty,
            bool,
            String,
        ) = if let Some(f) = &user {
            (
                f.min_args,
                f.max_args,
                f.arg_types.iter().map(|t| t.mask()).collect(),
                Ty::of(f.result.mask()),
                f.aggregate,
                f.name.clone(),
            )
        } else if let Some(s) = functions::lookup(name) {
            (
                s.min,
                s.max,
                s.args.to_vec(),
                s.ret,
                s.aggregate,
                s.name.to_string(),
            )
        } else {
            let mut all: Vec<&str> = functions::names().collect();
            all.extend(self.opts.functions.iter().map(|f| f.name.as_str()));
            let mut er = err(
                ErrorClass::UnknownFunction,
                format!("unknown function `{name}`"),
                e.span,
            );
            if let Some(s) = suggest(name, all) {
                er = er.with_help(format!("did you mean `{s}`?"));
            }
            return Err(er);
        };
        if args.len() < min || max.is_some_and(|m| args.len() > m) {
            let expected = match max {
                Some(m) if m == min => format!("{min}"),
                Some(m) => format!("{min} to {m}"),
                None => format!("at least {min}"),
            };
            return Err(err(
                ErrorClass::InvalidNumberOfArguments,
                format!(
                    "`{label}` takes {expected} argument(s) but {} were given",
                    args.len()
                ),
                e.span,
            ));
        }
        // `size((a)-->(b))` was removed from openCypher; use a pattern comprehension.
        if label == "size"
            && let Some(
                a @ Expr {
                    kind: ExprKind::PatternPredicate(_),
                    ..
                },
            ) = args.first()
        {
            return Err(ParseError::syntax(
                "`size()` of a pattern expression is not supported",
                a.span,
            )
            .with_help("use a pattern comprehension: `size([p = (a)-->(b) | p])`"));
        }
        if aggregate {
            let volatile = true;
            // Check argument types inside the aggregate scope.
            let mut tys = Vec::new();
            let r = {
                if self.aggs == Aggs::Forbidden {
                    return Err(err(
                        ErrorClass::InvalidAggregation,
                        format!("aggregate function `{label}` is not allowed here"),
                        e.span,
                    )
                    .with_help("aggregates can only be used in RETURN and WITH"));
                }
                if self.in_agg {
                    return Err(err(
                        ErrorClass::NestedAggregation,
                        "aggregate functions cannot be nested",
                        e.span,
                    ));
                }
                self.in_agg = true;
                let mut res: R<()> = Ok(());
                for a in args {
                    match self.infer(a) {
                        Ok(t) => tys.push(t),
                        Err(x) => {
                            res = Err(x);
                            break;
                        }
                    }
                    if volatile && let Some(sp) = find_volatile(a) {
                        res = Err(err(
                            ErrorClass::NonConstantExpression,
                            "a non-deterministic function cannot be aggregated",
                            sp,
                        ));
                        break;
                    }
                }
                self.in_agg = false;
                res
            };
            r?;
            for (i, (a, t)) in args.iter().zip(&tys).enumerate() {
                let m = masks.get(i).or(masks.last()).copied().unwrap_or(ANY);
                self.require(
                    a,
                    *t,
                    m,
                    &format!("argument {} of `{label}` has the wrong type", i + 1),
                )?;
            }
            return Ok(match label.as_str() {
                "min" | "max" => tys.first().copied().unwrap_or(Ty::ANY).nullable(),
                "collect" => Ty::list_of(tys.first().map_or(ANY, |t| t.mask & !NULL)),
                _ => ret,
            });
        }
        let mut tys = Vec::new();
        for a in args {
            tys.push(self.infer(a)?);
        }
        for (i, (a, t)) in args.iter().zip(&tys).enumerate() {
            let m = masks.get(i).or(masks.last()).copied().unwrap_or(ANY);
            self.require(
                a,
                *t,
                m,
                &format!("argument {} of `{label}` has the wrong type", i + 1),
            )?;
        }
        Ok(match label.as_str() {
            "coalesce" => tys.iter().fold(Ty::of(0), |acc, t| acc.union(*t)),
            "head" | "last" => tys[0].element().nullable(),
            "tail" | "reverse" => tys[0],
            _ => ret,
        })
    }
}

struct Proj<'p> {
    distinct: bool,
    star: bool,
    items: &'p [ReturnItem],
    order_by: &'p [SortItem],
    skip: &'p Option<Expr>,
    limit: &'p Option<Expr>,
    where_clause: Option<&'p Expr>,
    is_with: bool,
}

/// Depth-first search without recursion: the first node (in pre-order, children visited
/// right-to-left) for which `pred` holds.
fn find_node<'a>(root: &'a Expr, pred: &mut dyn FnMut(&'a Expr) -> bool) -> Option<&'a Expr> {
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if pred(n) {
            return Some(n);
        }
        n.for_each_child(&mut |c| stack.push(c));
    }
    None
}

/// First variable reference in `e`, if any (comprehension-local ones included; they cannot occur
/// in a constant anyway).
fn find_variable(e: &Expr, out: &mut Option<Span>) {
    if out.is_none() {
        *out = find_node(e, &mut |n| matches!(n.kind, ExprKind::Variable(_))).map(|n| n.span);
    }
}

fn find_volatile(e: &Expr) -> Option<Span> {
    find_node(e, &mut |n| {
        matches!(&n.kind, ExprKind::Call { name, .. }
            if functions::lookup(name).is_some_and(|s| s.volatile))
    })
    .map(|n| n.span)
}
