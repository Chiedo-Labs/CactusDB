# Bolt status codes

CactusDB returns Neo4j-style status codes in `FAILURE` messages (`code` up to Bolt 5.6, `neo4j_code`
from 5.7). **The classification, the second segment of the code, is the compatibility promise**:
drivers retry `TransientError` in managed transactions and do not retry `ClientError`. Message text
may change. Codes marked *Neo4j* exist in Neo4j's documented list; codes marked *CactusDB-specific*
reuse the same shape for conditions Neo4j reports differently. GQLSTATUS values (Bolt 5.7+) are
provisional and may change before 1.0.

| Condition | Code | Class | GQLSTATUS |
|---|---|---|---|
| Cypher syntax error | `Neo.ClientError.Statement.SyntaxError` (Neo4j) | client | 42001 |
| Valid Cypher the engine does not support yet | `Neo.ClientError.Statement.UnsupportedOperationError` (Neo4j) | client | 42000 |
| Semantic error (unknown variable, bad aggregation, ...) | `Neo.ClientError.Statement.SemanticError` (Neo4j) | client | 42001 |
| Type error at run time | `Neo.ClientError.Statement.TypeError` (Neo4j) | client | 22000 |
| Argument error | `Neo.ClientError.Statement.ArgumentError` (Neo4j) | client | 22000 |
| Arithmetic error / number out of range | `Neo.ClientError.Statement.ArithmeticError` (Neo4j) | client | 22000 |
| Parameter that cannot be converted, or a value that cannot be sent | `Neo.ClientError.Statement.TypeError` | client | 22000 |
| Other run-time failure | `Neo.DatabaseError.Statement.ExecutionFailed` (Neo4j) | database | 50N42 |
| Statement cancelled | `Neo.ClientError.Transaction.Terminated` (Neo4j) | client | 25000 |
| Statement or transaction time limit | `Neo.ClientError.Transaction.TransactionTimedOut` (Neo4j) | client | 25000 |
| Statement memory budget exceeded | `Neo.TransientError.General.TransactionMemoryLimit` | transient | 50N42 |
| Write queue full, or write latch not acquired in time | `Neo.TransientError.Transaction.AcquireLockTimeout` (Neo4j; reused) | transient | 25000 |
| Transaction evicted while idle | `Neo.ClientError.Transaction.Terminated` | client | 25000 |
| Transaction exceeded its maximum duration | `Neo.ClientError.Transaction.TransactionTimedOut` | client | 25000 |
| Statement after a failed statement in a transaction | `Neo.ClientError.Transaction.TransactionMarkedAsFailed` | client | 25000 |
| Write in a read transaction (access mode `r`) | `Neo.ClientError.General.ReadOnly` (Neo4j) | client | 42501 |
| Write by a `read-only` user | `Neo.ClientError.Security.Forbidden` (Neo4j) | client | 42501 |
| Impersonation (`imp_user`) | `Neo.ClientError.Security.Forbidden` | client | 42501 |
| Bad credentials, unknown user, disabled user, unsupported scheme | `Neo.ClientError.Security.Unauthorized` (Neo4j) | client | 28000 |
| Too many failed logons for a name | `Neo.ClientError.Security.AuthenticationRateLimit` (Neo4j) | client | 28000 |
| Unknown graph (`db`) name, an invalid name, or `DROP GRAPH` of a missing graph | `Neo.ClientError.Database.DatabaseNotFound` (Neo4j) | client | 42000 |
| `CREATE GRAPH` of an existing graph | `Neo.ClientError.Database.ExistingDatabaseFound` (Neo4j) | client | 42000 |
| Creating a graph beyond `graphs.max_graphs` | `Neo.ClientError.Request.Invalid` | client | 42000 |
| Creating or dropping a graph without the `admin` role | `Neo.ClientError.Security.Forbidden` | client | 42501 |
| Read transaction killed because its snapshot grew too old or fell too far behind (M7) | `Neo.TransientError.Transaction.Terminated` | transient | 25000 |
| A graph dropped while a transaction on it was open: the write or commit | `Neo.TransientError.General.DatabaseUnavailable` | transient | 50N42 |
| Message not valid in the current state, wrong fields | `Neo.ClientError.Request.Invalid` (Neo4j) | client | 42000 |
| Bytes that are not valid PackStream | `Neo.ClientError.Request.InvalidFormat` (Neo4j) | client | 42000 |
| Storage unavailable (failed log write) | `Neo.TransientError.General.DatabaseUnavailable` (Neo4j) | transient | 50N42 |
| Anything else (I/O, corruption, internal) | `Neo.DatabaseError.General.UnknownError` (Neo4j) | database | 50N42 |

A failed logon, a protocol violation and a malformed message are answered with `FAILURE` and then the
connection is closed. Every other failure leaves the connection usable after `RESET`.
