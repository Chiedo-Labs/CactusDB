//! Engine errors.

use std::fmt;

use cactusdb_cypher::{ErrorKind, ParseError};

/// Errors returned by the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The requested feature is not implemented yet.
    Unsupported(&'static str),
    /// The query text is not valid in the supported grammar. `rendered` shows the location.
    Syntax {
        /// The underlying parse error (boxed: it carries help text and related spans).
        error: Box<ParseError>,
        /// A multi-line, caret-annotated message.
        rendered: String,
    },
    /// The query is valid syntax but valid openCypher that this milestone does not implement.
    UnsupportedSyntax {
        /// The underlying parse error (boxed: it carries help text and related spans).
        error: Box<ParseError>,
        /// A multi-line, caret-annotated message.
        rendered: String,
    },
    /// The query is syntactically valid but meaningless (unknown variable, bad type, ...).
    Semantic {
        /// What is wrong.
        message: String,
        /// The openCypher TCK detail name, e.g. `UndefinedVariable`.
        detail: &'static str,
    },
    /// A runtime failure while executing (type mismatch, overflow, bad parameter, ...).
    Runtime(String),
    /// A runtime failure with a stable class (`TypeError`, `ArgumentError`, `ArithmeticError`,
    /// `NumberOutOfRange`, ...), matching the openCypher TCK's classification.
    Classified {
        /// The error class.
        class: &'static str,
        /// What went wrong.
        message: String,
    },
    /// The query was cancelled through its [`crate::CancelToken`].
    Cancelled,
    /// The query ran past its time limit.
    Timeout,
    /// The query needed more memory than its limit.
    MemoryLimit {
        /// The configured limit in bytes.
        limit: usize,
    },
    /// The sparse-matrix backend failed.
    Matrix(cactusdb_matrix::Error),
    /// A transaction could not start, continue or commit (see [`TxErrorKind`]).
    Transaction {
        /// What happened.
        kind: TxErrorKind,
        /// A human-readable description.
        message: String,
    },
    /// A file operation failed (write-ahead log, snapshot, CSV import/export).
    Io(String),
    /// Persistent data failed validation: a bad checksum, a malformed record, an unknown format.
    Corrupt(String),
}

/// Why a transaction failed. [`TxErrorKind::is_transient`] failures may succeed if retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TxErrorKind {
    /// The writer queue is full (backpressure); retry later.
    WriteQueueFull,
    /// Waiting for the write latch took longer than the acquire timeout; retry later.
    WriteLockTimeout,
    /// The transaction held the write latch longer than its maximum duration and was evicted.
    MaxDurationExceeded,
    /// The transaction was idle past the idle timeout while another writer waited and was evicted.
    IdleTimeout,
    /// An earlier statement failed, so the transaction can only be rolled back.
    Failed,
    /// The transaction was already committed or rolled back.
    Closed,
    /// A write was attempted in a read-only transaction.
    ReadOnly,
    /// The database is closed or in an unusable state (for example after a failed WAL write).
    Unavailable,
    /// A read transaction was killed by the memory-governance policy because its snapshot grew
    /// too old (or too far behind the newest version); begin a new one.
    SnapshotExpired,
}

impl TxErrorKind {
    /// `true` if the same work may succeed when retried (queue or lock contention, eviction).
    pub fn is_transient(self) -> bool {
        matches!(
            self,
            TxErrorKind::WriteQueueFull
                | TxErrorKind::WriteLockTimeout
                | TxErrorKind::MaxDurationExceeded
                | TxErrorKind::IdleTimeout
        )
    }

    fn name(self) -> &'static str {
        match self {
            TxErrorKind::WriteQueueFull => "WriteQueueFull",
            TxErrorKind::WriteLockTimeout => "WriteLockTimeout",
            TxErrorKind::MaxDurationExceeded => "TransactionTimeout",
            TxErrorKind::IdleTimeout => "TransactionIdleTimeout",
            TxErrorKind::Failed => "TransactionFailed",
            TxErrorKind::Closed => "TransactionClosed",
            TxErrorKind::ReadOnly => "ReadOnlyTransaction",
            TxErrorKind::Unavailable => "DatabaseUnavailable",
            TxErrorKind::SnapshotExpired => "SnapshotExpired",
        }
    }
}

impl Error {
    pub(crate) fn from_parse(error: ParseError, source: &str) -> Self {
        let rendered = error.render(source);
        match error.kind {
            ErrorKind::Syntax => Error::Syntax {
                error: Box::new(error),
                rendered,
            },
            ErrorKind::Unsupported => Error::UnsupportedSyntax {
                error: Box::new(error),
                rendered,
            },
            _ => Error::Semantic {
                detail: error.class.tck_name(),
                // Located, caret-annotated text, like the other front-end errors.
                message: rendered,
            },
        }
    }

    pub(crate) fn tx(kind: TxErrorKind, message: impl Into<String>) -> Self {
        Error::Transaction {
            kind,
            message: message.into(),
        }
    }

    pub(crate) fn io(context: &str, e: &std::io::Error) -> Self {
        Error::Io(format!("{context}: {e}"))
    }

    /// `true` if retrying the same work may succeed (see [`TxErrorKind::is_transient`]).
    pub fn is_transient(&self) -> bool {
        matches!(self, Error::Transaction { kind, .. } if kind.is_transient())
    }

    pub(crate) fn semantic(msg: impl Into<String>) -> Self {
        Error::Semantic {
            message: msg.into(),
            detail: "SemanticError",
        }
    }

    /// The TCK-style detail name of a compile-time or runtime failure (`UndefinedVariable`,
    /// `InvalidArgumentType`, ...), when one is known.
    pub fn detail(&self) -> Option<&str> {
        match self {
            Error::Semantic { detail, .. } => Some(detail),
            Error::Syntax { error, .. } | Error::UnsupportedSyntax { error, .. } => {
                Some(error.class.tck_name())
            }
            Error::Classified { message, .. } => message.split_once(':').map(|(d, _)| d),
            _ => None,
        }
    }

    pub(crate) fn runtime(msg: impl Into<String>) -> Self {
        Error::Runtime(msg.into())
    }

    pub(crate) fn classified(class: &'static str, msg: impl Into<String>) -> Self {
        Error::Classified {
            class,
            message: msg.into(),
        }
    }

    pub(crate) fn type_error(msg: impl Into<String>) -> Self {
        Self::classified("TypeError", msg)
    }

    pub(crate) fn argument(msg: impl Into<String>) -> Self {
        Self::classified("ArgumentError", msg)
    }

    /// The openCypher error class of a runtime failure, if it has one.
    pub fn class(&self) -> Option<&'static str> {
        match self {
            Error::Classified { class, .. } => Some(class),
            Error::Cancelled => Some("QueryCancelled"),
            Error::Timeout => Some("QueryTimeout"),
            Error::MemoryLimit { .. } => Some("MemoryLimitExceeded"),
            Error::Transaction { kind, .. } => Some(kind.name()),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unsupported(what) => write!(f, "unsupported: {what}"),
            Error::Syntax { rendered, .. } | Error::UnsupportedSyntax { rendered, .. } => {
                write!(f, "{rendered}")
            }
            Error::Semantic { message, .. } => write!(f, "semantic error: {message}"),
            Error::Runtime(m) => write!(f, "runtime error: {m}"),
            Error::Classified { class, message } => write!(f, "{class}: {message}"),
            Error::Cancelled => write!(f, "query cancelled"),
            Error::Timeout => write!(f, "query exceeded its time limit"),
            Error::MemoryLimit { limit } => {
                write!(f, "query exceeded its memory limit of {limit} bytes")
            }
            Error::Matrix(e) => write!(f, "{e}"),
            Error::Transaction { kind, message } => write!(f, "{}: {message}", kind.name()),
            Error::Io(m) => write!(f, "i/o error: {m}"),
            Error::Corrupt(m) => write!(f, "corrupt data: {m}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Syntax { error, .. } | Error::UnsupportedSyntax { error, .. } => {
                Some(error.as_ref())
            }
            Error::Matrix(e) => Some(e),
            _ => None,
        }
    }
}

impl From<cactusdb_matrix::Error> for Error {
    fn from(e: cactusdb_matrix::Error) -> Self {
        Error::Matrix(e)
    }
}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, Error>;
