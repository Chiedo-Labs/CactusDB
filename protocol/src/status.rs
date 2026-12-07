//! Failure metadata: the documented subset of Neo4j status codes (`docs/bolt-status-codes.md`) and
//! the GQL status fields Bolt 5.7+ adds. Mapping an engine error to a status lives in the server.
//!
//! Drivers act on the *classification* (the second segment of the code: `ClientError`,
//! `TransientError`, `DatabaseError`): transient errors are retried by managed transactions,
//! client errors are not. Message text is not a compatibility promise.

use crate::packstream::Pack;

/// The classification drivers branch on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Classification {
    /// The request is wrong; retrying the same request will not help.
    Client,
    /// The server could not serve the request right now; retrying may help.
    Transient,
    /// The server failed.
    Database,
}

impl Classification {
    /// A fixed label for metrics.
    pub fn label(self) -> &'static str {
        match self {
            Classification::Client => "client",
            Classification::Transient => "transient",
            Classification::Database => "database",
        }
    }
}

/// A failure ready to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The Neo4j-style status code.
    pub code: &'static str,
    /// A human-readable message (not stable).
    pub message: String,
    /// The GQLSTATUS value sent from Bolt 5.7.
    pub gql_status: &'static str,
    /// The GQLSTATUS description.
    pub description: &'static str,
}

/// GQLSTATUS code and description for this class of failure.
pub const GQL_SYNTAX: (&str, &str) = (
    "42001",
    "error: syntax error or access rule violation - invalid syntax",
);
/// GQLSTATUS code and description for this class of failure.
pub const GQL_ACCESS: (&str, &str) = (
    "42501",
    "error: syntax error or access rule violation - insufficient privilege",
);
/// GQLSTATUS code and description for this class of failure.
pub const GQL_DATA: (&str, &str) = ("22000", "error: data exception");
/// GQLSTATUS code and description for this class of failure.
pub const GQL_TX: (&str, &str) = ("25000", "error: invalid transaction state");
/// GQLSTATUS code and description for this class of failure.
pub const GQL_AUTH: (&str, &str) = ("28000", "error: invalid authorization specification");
/// GQLSTATUS code and description for this class of failure.
pub const GQL_REQUEST: (&str, &str) = ("42000", "error: syntax error or access rule violation");
/// GQLSTATUS code and description for this class of failure.
pub const GQL_INTERNAL: (&str, &str) = (
    "50N42",
    "error: general processing exception - unexpected error",
);

impl Status {
    /// A status with an explicit code and GQL status pair (used by hosts that map their own errors).
    pub fn new(
        code: &'static str,
        gql: (&'static str, &'static str),
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            gql_status: gql.0,
            description: gql.1,
        }
    }

    /// `Neo.ClientError.Request.Invalid`: a message that is not valid in the current state.
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new("Neo.ClientError.Request.Invalid", GQL_REQUEST, message)
    }

    /// `Neo.ClientError.Request.InvalidFormat`: bytes that are not valid Bolt or PackStream.
    pub fn invalid_format(message: impl Into<String>) -> Self {
        Self::new(
            "Neo.ClientError.Request.InvalidFormat",
            GQL_REQUEST,
            message,
        )
    }

    /// `Neo.ClientError.Security.Unauthorized`: bad credentials or not logged on.
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new("Neo.ClientError.Security.Unauthorized", GQL_AUTH, message)
    }

    /// `Neo.ClientError.Security.AuthenticationRateLimit`: too many failed logons.
    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::new(
            "Neo.ClientError.Security.AuthenticationRateLimit",
            GQL_AUTH,
            message,
        )
    }

    /// `Neo.ClientError.Security.Forbidden`: the role does not allow the operation.
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new("Neo.ClientError.Security.Forbidden", GQL_ACCESS, message)
    }

    /// `Neo.ClientError.Database.DatabaseNotFound`.
    pub fn database_not_found(name: &str) -> Self {
        Self::new(
            "Neo.ClientError.Database.DatabaseNotFound",
            GQL_REQUEST,
            format!("database `{name}` does not exist"),
        )
    }

    /// `Neo.ClientError.Database.ExistingDatabaseFound`: a graph with that name already exists.
    pub fn graph_exists(name: &str) -> Self {
        Self::new(
            "Neo.ClientError.Database.ExistingDatabaseFound",
            GQL_REQUEST,
            format!("graph `{name}` already exists"),
        )
    }

    /// `Neo.ClientError.Transaction.TransactionTimedOut`.
    pub fn tx_timed_out(message: impl Into<String>) -> Self {
        Self::new(
            "Neo.ClientError.Transaction.TransactionTimedOut",
            GQL_TX,
            message,
        )
    }

    /// `Neo.ClientError.Statement.TypeError` for a parameter that cannot be converted.
    pub fn bad_parameter(message: impl Into<String>) -> Self {
        Self::new("Neo.ClientError.Statement.TypeError", GQL_DATA, message)
    }

    /// The classification of this status.
    pub fn classification(&self) -> Classification {
        classify(self.code)
    }

    /// The FAILURE metadata map for the negotiated Bolt minor version.
    ///
    /// Below 5.7 the code travels in `code`; from 5.7 it is `neo4j_code` next to the GQL fields.
    /// Sending the wrong field makes drivers report an unknown database error.
    pub fn metadata(&self, minor: u8) -> Pack {
        if minor >= 7 {
            Pack::map([
                ("neo4j_code", Pack::str(self.code)),
                ("message", Pack::str(self.message.clone())),
                ("gql_status", Pack::str(self.gql_status)),
                ("description", Pack::str(self.description)),
                (
                    "diagnostic_record",
                    Pack::map([
                        ("OPERATION", Pack::str("")),
                        ("OPERATION_CODE", Pack::str("0")),
                        ("CURRENT_SCHEMA", Pack::str("/")),
                    ]),
                ),
            ])
        } else {
            Pack::map([
                ("code", Pack::str(self.code)),
                ("message", Pack::str(self.message.clone())),
            ])
        }
    }
}

/// The classification a status code carries.
pub fn classify(code: &str) -> Classification {
    match code.split('.').nth(1) {
        Some("ClientError") => Classification::Client,
        Some("TransientError") => Classification::Transient,
        _ => Classification::Database,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_follows_the_code() {
        assert_eq!(
            classify("Neo.ClientError.Statement.SyntaxError"),
            Classification::Client
        );
        assert_eq!(
            classify("Neo.TransientError.General.DatabaseUnavailable"),
            Classification::Transient
        );
        assert_eq!(
            classify("Neo.DatabaseError.General.UnknownError"),
            Classification::Database
        );
        assert_eq!(classify("garbage"), Classification::Database);
    }

    #[test]
    fn failure_metadata_changes_shape_at_5_7() {
        let s = Status::unauthorized("no");
        let old = s.metadata(6);
        assert!(old.get("code").is_some() && old.get("neo4j_code").is_none());
        assert!(old.get("gql_status").is_none());
        let new = s.metadata(7);
        assert!(new.get("neo4j_code").is_some() && new.get("code").is_none());
        assert_eq!(new.get("gql_status").and_then(Pack::as_str), Some("28000"));
        assert!(new.get("diagnostic_record").is_some());
        assert!(s.metadata(8).get("neo4j_code").is_some());
    }
}
