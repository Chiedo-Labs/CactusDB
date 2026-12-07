//! Failure metadata. The status types and the documented codes live in the shared protocol crate;
//! this module adds the mapping from engine errors (`docs/bolt-status-codes.md`).
//!
//! Drivers act on the *classification* (the second segment of the code: `ClientError`,
//! `TransientError`, `DatabaseError`): transient errors are retried by managed transactions,
//! client errors are not. Message text is not a compatibility promise.

use cactusdb_graph::{Error, TxErrorKind};

pub use cactusdb_protocol::status::*;

/// Maps an engine error to a status. `read_only_role` turns "a read transaction cannot write" into
/// a permission error, since for such a role every transaction is a read transaction.
pub fn from_engine(e: &Error, read_only_role: bool) -> Status {
    let msg = e.to_string();
    match e {
        Error::Syntax { .. } => {
            Status::new("Neo.ClientError.Statement.SyntaxError", GQL_SYNTAX, msg)
        }
        Error::UnsupportedSyntax { .. } | Error::Unsupported(_) => Status::new(
            "Neo.ClientError.Statement.UnsupportedOperationError",
            GQL_REQUEST,
            msg,
        ),
        Error::Semantic { .. } => {
            Status::new("Neo.ClientError.Statement.SemanticError", GQL_SYNTAX, msg)
        }
        Error::Classified { class, .. } => {
            let code = match *class {
                "TypeError" => "Neo.ClientError.Statement.TypeError",
                "ArithmeticError" | "NumberOutOfRange" => {
                    "Neo.ClientError.Statement.ArithmeticError"
                }
                "ArgumentError" => "Neo.ClientError.Statement.ArgumentError",
                "Forbidden" => return Status::forbidden(msg),
                "GraphExists" => {
                    return Status::new(
                        "Neo.ClientError.Database.ExistingDatabaseFound",
                        GQL_REQUEST,
                        msg,
                    );
                }
                "GraphNotFound" => {
                    return Status::new(
                        "Neo.ClientError.Database.DatabaseNotFound",
                        GQL_REQUEST,
                        msg,
                    );
                }
                "GraphLimit" => {
                    return Status::new("Neo.ClientError.Request.Invalid", GQL_REQUEST, msg);
                }
                "ConstraintValidationFailed" => "Neo.ClientError.Schema.ConstraintValidationFailed",
                "ConstraintCreationFailed" => "Neo.ClientError.Schema.ConstraintCreationFailed",
                "IndexAlreadyExists" => "Neo.ClientError.Schema.IndexWithNameAlreadyExists",
                "ConstraintAlreadyExists" => {
                    "Neo.ClientError.Schema.ConstraintWithNameAlreadyExists"
                }
                "EquivalentSchemaRuleAlreadyExists" => {
                    "Neo.ClientError.Schema.EquivalentSchemaRuleAlreadyExists"
                }
                "IndexNotFound" => "Neo.ClientError.Schema.IndexNotFound",
                "ConstraintNotFound" => "Neo.ClientError.Schema.ConstraintNotFound",
                "IndexBelongsToConstraint" => "Neo.ClientError.Schema.IndexBelongsToConstraint",
                _ => "Neo.ClientError.Statement.ArgumentError",
            };
            Status::new(code, GQL_DATA, msg)
        }
        Error::Runtime(_) => Status::new(
            "Neo.DatabaseError.Statement.ExecutionFailed",
            GQL_INTERNAL,
            msg,
        ),
        Error::Cancelled => Status::new("Neo.ClientError.Transaction.Terminated", GQL_TX, msg),
        Error::Timeout => Status::tx_timed_out(msg),
        Error::MemoryLimit { .. } => Status::new(
            "Neo.TransientError.General.TransactionMemoryLimit",
            GQL_INTERNAL,
            msg,
        ),
        Error::Transaction { kind, .. } => match kind {
            TxErrorKind::WriteQueueFull | TxErrorKind::WriteLockTimeout => Status::new(
                "Neo.TransientError.Transaction.AcquireLockTimeout",
                GQL_TX,
                msg,
            ),
            TxErrorKind::MaxDurationExceeded => Status::tx_timed_out(msg),
            // The snapshot was released by the memory policy; a new transaction works, so drivers
            // should retry it.
            TxErrorKind::SnapshotExpired => {
                Status::new("Neo.TransientError.Transaction.Terminated", GQL_TX, msg)
            }
            TxErrorKind::IdleTimeout => {
                Status::new("Neo.ClientError.Transaction.Terminated", GQL_TX, msg)
            }
            TxErrorKind::Failed => Status::new(
                "Neo.ClientError.Transaction.TransactionMarkedAsFailed",
                GQL_TX,
                msg,
            ),
            TxErrorKind::Closed => Status::invalid_request(msg),
            TxErrorKind::ReadOnly if read_only_role => {
                Status::forbidden("the role of this user does not allow writes")
            }
            TxErrorKind::ReadOnly => {
                Status::new("Neo.ClientError.General.ReadOnly", GQL_ACCESS, msg)
            }
            TxErrorKind::Unavailable => Status::new(
                "Neo.TransientError.General.DatabaseUnavailable",
                GQL_INTERNAL,
                msg,
            ),
            _ => Status::new("Neo.DatabaseError.General.UnknownError", GQL_INTERNAL, msg),
        },
        _ => Status::new("Neo.DatabaseError.General.UnknownError", GQL_INTERNAL, msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transaction_errors_map_to_the_documented_classes() {
        let tx = |kind| Error::Transaction {
            kind,
            message: "m".into(),
        };
        for (kind, class) in [
            (TxErrorKind::WriteQueueFull, Classification::Transient),
            (TxErrorKind::WriteLockTimeout, Classification::Transient),
            (TxErrorKind::Unavailable, Classification::Transient),
            (TxErrorKind::MaxDurationExceeded, Classification::Client),
            (TxErrorKind::SnapshotExpired, Classification::Transient),
            (TxErrorKind::IdleTimeout, Classification::Client),
            (TxErrorKind::Failed, Classification::Client),
            (TxErrorKind::ReadOnly, Classification::Client),
        ] {
            assert_eq!(
                from_engine(&tx(kind), false).classification(),
                class,
                "{kind:?}"
            );
        }
        assert_eq!(
            from_engine(&tx(TxErrorKind::ReadOnly), true).code,
            "Neo.ClientError.Security.Forbidden"
        );
        assert_eq!(
            from_engine(&Error::Timeout, false).code,
            "Neo.ClientError.Transaction.TransactionTimedOut"
        );
        assert_eq!(
            from_engine(&Error::Io("x".into()), false).classification(),
            Classification::Database
        );
    }
}
