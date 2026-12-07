//! Source spans and located diagnostics.
//!
//! Every problem the front end reports, whether lexical, syntactic or semantic, is a
//! [`ParseError`]: a message, a [`Span`], an [`ErrorClass`] that is stable and machine-readable,
//! optional *help* text with suggestions, and optional secondary spans.

use std::fmt;

/// A half-open byte range `start..end` into the query text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    /// First byte.
    pub start: usize,
    /// One past the last byte.
    pub end: usize,
}

impl Span {
    /// Creates a span.
    pub fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    /// The smallest span covering both.
    pub fn to(self, other: Span) -> Span {
        Span::new(self.start.min(other.start), self.end.max(other.end))
    }

    /// The text this span covers.
    pub fn slice<'a>(&self, source: &'a str) -> &'a str {
        source.get(self.start..self.end).unwrap_or("")
    }
}

/// Broad phase a diagnostic comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The text is not valid openCypher (lexical or grammatical).
    Syntax,
    /// Valid openCypher that CactusDB does not implement.
    Unsupported,
    /// Grammatically valid but meaningless: scoping, typing or aggregation errors.
    Semantic,
}

/// Machine-readable error classes. The names match the *detail* names used by the openCypher TCK
/// for compile-time errors, so conformance tests can compare them directly (see
/// [`ErrorClass::tck_name`]). The enum is `non_exhaustive`: new classes may be added.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorClass {
    /// Any other grammar violation.
    UnexpectedSyntax,
    /// A number literal that cannot be lexed (`0x`, `12h4`).
    InvalidNumberLiteral,
    /// An integer literal outside the 64-bit range.
    IntegerOverflow,
    /// A float literal that overflows to infinity.
    FloatingPointOverflow,
    /// A bad `\u` escape in a string.
    InvalidUnicodeLiteral,
    /// A character that cannot start a token (for example an em dash).
    InvalidUnicodeCharacter,
    /// A malformed relationship range such as `[:T..]` or `[:T*-2]`.
    InvalidRelationshipPattern,
    /// A variable that is not in scope.
    UndefinedVariable,
    /// A variable bound twice in a place where that is not allowed.
    VariableAlreadyBound,
    /// A variable used as two incompatible kinds (node, relationship, path, value).
    VariableTypeConflict,
    /// The same relationship variable twice in one pattern.
    RelationshipUniquenessViolation,
    /// Two projected columns with the same name.
    ColumnNameConflict,
    /// A `WITH` item that is not a variable and has no alias.
    NoExpressionAlias,
    /// `RETURN *` with nothing in scope.
    NoVariablesInScope,
    /// A call to an unknown function.
    UnknownFunction,
    /// A function or procedure called with the wrong number of arguments.
    InvalidNumberOfArguments,
    /// An operand or argument whose type can never be valid.
    InvalidArgumentType,
    /// An aggregate used where aggregation is not allowed.
    InvalidAggregation,
    /// An aggregate nested in another aggregate.
    NestedAggregation,
    /// A mixed aggregating expression whose non-aggregate part is not a grouping key.
    AmbiguousAggregationExpression,
    /// A non-constant expression where a constant is required (`SKIP`, `LIMIT`).
    NonConstantExpression,
    /// A negative `SKIP`/`LIMIT` literal.
    NegativeIntegerArgument,
    /// `UNION` mixed with `UNION ALL`, or an updating clause in a read-only subquery.
    InvalidClauseComposition,
    /// `UNION` branches with different column names.
    DifferentColumnsInUnion,
    /// `CREATE`/`MERGE` of a relationship without exactly one type.
    NoSingleRelationshipType,
    /// `CREATE`/`MERGE` of an undirected relationship.
    RequiresDirectedRelationship,
    /// `CREATE`/`MERGE` of a variable-length relationship.
    CreatingVarLength,
    /// `DELETE` of something that is not an entity (`DELETE n:Label`, `DELETE 1 + 1`).
    InvalidDelete,
    /// A `$param` used as a pattern property map where only a literal map is allowed.
    InvalidParameterUse,
    /// A parameter that was required but not supplied.
    MissingParameter,
    /// A procedure that is not registered.
    ProcedureNotFound,
    /// Implicit arguments (`CALL p`) combined with `YIELD` or in-query use.
    InvalidArgumentPassingMode,
}

impl ErrorClass {
    /// The detail name used by the openCypher TCK, for example `"UndefinedVariable"`.
    pub fn tck_name(self) -> &'static str {
        match self {
            Self::UnexpectedSyntax => "UnexpectedSyntax",
            Self::InvalidNumberLiteral => "InvalidNumberLiteral",
            Self::IntegerOverflow => "IntegerOverflow",
            Self::FloatingPointOverflow => "FloatingPointOverflow",
            Self::InvalidUnicodeLiteral => "InvalidUnicodeLiteral",
            Self::InvalidUnicodeCharacter => "InvalidUnicodeCharacter",
            Self::InvalidRelationshipPattern => "InvalidRelationshipPattern",
            Self::UndefinedVariable => "UndefinedVariable",
            Self::VariableAlreadyBound => "VariableAlreadyBound",
            Self::VariableTypeConflict => "VariableTypeConflict",
            Self::RelationshipUniquenessViolation => "RelationshipUniquenessViolation",
            Self::ColumnNameConflict => "ColumnNameConflict",
            Self::NoExpressionAlias => "NoExpressionAlias",
            Self::NoVariablesInScope => "NoVariablesInScope",
            Self::UnknownFunction => "UnknownFunction",
            Self::InvalidNumberOfArguments => "InvalidNumberOfArguments",
            Self::InvalidArgumentType => "InvalidArgumentType",
            Self::InvalidAggregation => "InvalidAggregation",
            Self::NestedAggregation => "NestedAggregation",
            Self::AmbiguousAggregationExpression => "AmbiguousAggregationExpression",
            Self::NonConstantExpression => "NonConstantExpression",
            Self::NegativeIntegerArgument => "NegativeIntegerArgument",
            Self::InvalidClauseComposition => "InvalidClauseComposition",
            Self::DifferentColumnsInUnion => "DifferentColumnsInUnion",
            Self::NoSingleRelationshipType => "NoSingleRelationshipType",
            Self::RequiresDirectedRelationship => "RequiresDirectedRelationship",
            Self::CreatingVarLength => "CreatingVarLength",
            Self::InvalidDelete => "InvalidDelete",
            Self::InvalidParameterUse => "InvalidParameterUse",
            Self::MissingParameter => "MissingParameter",
            Self::ProcedureNotFound => "ProcedureNotFound",
            Self::InvalidArgumentPassingMode => "InvalidArgumentPassingMode",
        }
    }

    /// The TCK error *category* (`SyntaxError`, `ParameterMissing`, `ProcedureError`).
    pub fn tck_category(self) -> &'static str {
        match self {
            Self::MissingParameter => "ParameterMissing",
            Self::ProcedureNotFound => "ProcedureError",
            _ => "SyntaxError",
        }
    }
}

/// A located diagnostic (semantic analysis reports through the same type, see [`ParseError::kind`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ParseError {
    /// Syntax error, unsupported construct or semantic error.
    pub kind: ErrorKind,
    /// Stable machine-readable class.
    pub class: ErrorClass,
    /// Human-readable message (not a stable API).
    pub message: String,
    /// Where it happened.
    pub span: Span,
    /// Suggestions, such as "did you mean `count`?" (not a stable API).
    pub help: Vec<String>,
    /// Secondary locations with a short label, such as "first bound here".
    pub related: Vec<(Span, String)>,
}

/// Alias that reads better where semantic errors are handled.
pub type Diagnostic = ParseError;

impl ParseError {
    pub(crate) fn new(
        kind: ErrorKind,
        class: ErrorClass,
        message: impl Into<String>,
        span: Span,
    ) -> Self {
        Self {
            kind,
            class,
            message: message.into(),
            span,
            help: Vec::new(),
            related: Vec::new(),
        }
    }

    pub(crate) fn syntax(message: impl Into<String>, span: Span) -> Self {
        Self::new(
            ErrorKind::Syntax,
            ErrorClass::UnexpectedSyntax,
            message,
            span,
        )
    }

    pub(crate) fn syntax_class(class: ErrorClass, message: impl Into<String>, span: Span) -> Self {
        Self::new(ErrorKind::Syntax, class, message, span)
    }

    /// An error for a construct that parses but that an engine does not implement yet.
    pub fn unsupported(message: impl Into<String>, span: Span) -> Self {
        Self::new(
            ErrorKind::Unsupported,
            ErrorClass::UnexpectedSyntax,
            message,
            span,
        )
    }

    pub(crate) fn semantic(class: ErrorClass, message: impl Into<String>, span: Span) -> Self {
        Self::new(ErrorKind::Semantic, class, message, span)
    }

    pub(crate) fn with_help(mut self, help: impl Into<String>) -> Self {
        self.help.push(help.into());
        self
    }

    pub(crate) fn with_related(mut self, span: Span, label: impl Into<String>) -> Self {
        self.related.push((span, label.into()));
        self
    }

    /// One-based `(line, column)` of the start of the error, counting characters.
    pub fn line_col(&self, source: &str) -> (usize, usize) {
        line_col(source, self.span.start)
    }

    /// Renders the error with the offending line, a caret marker, related locations and help.
    pub fn render(&self, source: &str) -> String {
        let (line, col) = self.line_col(source);
        let mut out = format!(
            "{} [{}] at line {line}, column {col}: {}\n{}",
            match self.kind {
                ErrorKind::Syntax => "syntax error",
                ErrorKind::Unsupported => "not supported yet",
                ErrorKind::Semantic => "semantic error",
            },
            self.class.tck_name(),
            self.message,
            snippet(source, self.span, None)
        );
        for (span, label) in &self.related {
            out.push('\n');
            out.push_str(&snippet(source, *span, Some(label)));
        }
        for h in &self.help {
            out.push_str("\n  help: ");
            out.push_str(h);
        }
        out
    }
}

fn line_col(source: &str, offset: usize) -> (usize, usize) {
    let mut off = offset.min(source.len());
    while !source.is_char_boundary(off) {
        off -= 1;
    }
    let upto = &source[..off];
    let line = upto.matches('\n').count() + 1;
    let col = upto.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    (line, col)
}

fn snippet(source: &str, span: Span, label: Option<&str>) -> String {
    let (line, col) = line_col(source, span.start);
    let text = source.lines().nth(line - 1).unwrap_or("");
    let avail = text.chars().count().saturating_sub(col - 1).max(1);
    let width = span.slice(source).chars().count().clamp(1, avail);
    format!(
        "  {text}\n  {}{}{}",
        " ".repeat(col - 1),
        "^".repeat(width),
        label.map(|l| format!(" {l}")).unwrap_or_default()
    )
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (at byte {})", self.message, self.span.start)
    }
}

impl std::error::Error for ParseError {}

/// Levenshtein-based "did you mean" suggestion: the closest candidate within a small distance.
pub(crate) fn suggest<'a>(
    word: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let w = word.to_lowercase();
    let limit = (w.chars().count() / 3).clamp(1, 3);
    candidates
        .into_iter()
        .map(|c| (edit_distance(&w, &c.to_lowercase()), c))
        .filter(|(d, _)| *d <= limit && *d > 0)
        .min_by_key(|(d, _)| *d)
        .map(|(_, c)| c)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur.push((prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}
