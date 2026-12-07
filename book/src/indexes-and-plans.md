# Indexes, constraints and query plans

> Status: implemented for node properties. Relationship property indexes are not supported yet.

Without an index, `MATCH (p:Person) WHERE p.id = 1234` looks at every person. With one, it looks at
one. Separately from indexes, CactusDB's optimizer decides *where a pattern starts* and *in which
order it is walked* from statistics about your data, so `MATCH (p:Person)-[:LIVES_IN]->(c:City
{name: 'Nairobi'})` finds the city first and walks the relationship backwards, whichever way you wrote
it.

## Indexes

```cypher
CREATE INDEX FOR (p:Person) ON (p.id)                       // range index (the default)
CREATE INDEX person_name FOR (p:Person) ON (p.name)         // named
CREATE HASH INDEX FOR (p:Person) ON (p.email)               // equality only, cheaper to maintain
CREATE INDEX FOR (p:Person) ON (p.city, p.age)              // composite
CREATE INDEX person_id IF NOT EXISTS FOR (p:Person) ON (p.id)
DROP INDEX person_name
DROP INDEX person_name IF EXISTS
SHOW INDEXES
```

Creating an index fills it from the existing data. Index definitions are logged and snapshotted
with the data; the index contents are rebuilt when the database opens.

| Kind | Serves |
|---|---|
| Range | `=`, `IN`, `<`, `<=`, `>`, `>=`, `STARTS WITH`, `IS NOT NULL` |
| Hash | `=` and `IN` on every indexed property |

What to know:

* Only nodes with the label **and** a non-null value for every indexed property are in an index.
  That is why a **composite** index is used only when the query has a predicate on *every* column
  that implies a value (`=`, a comparison, `IN`, `STARTS WITH` or `IS NOT NULL`): with a predicate on
  the first column alone, nodes lacking the second property would be missing from the index, so the
  optimizer scans instead. Equality on leading columns plus a range on the next works.
* Numbers compare by value: an index on an integer property answers `n.age = 7.0`.
* Strings, numbers and booleans can be range-scanned; other values (lists, dates, points) are
  indexed for equality only.
* Whether an index is *used* is a cost decision. On a tiny label, or for a predicate that matches
  most nodes, scanning is cheaper and is what you get. `EXPLAIN` shows which.
* Index changes are part of the transaction: a transaction sees its own changes, other readers see
  them only after commit, and a rollback leaves nothing behind.

## Constraints

```cypher
CREATE CONSTRAINT FOR (u:User) REQUIRE u.id IS UNIQUE
CREATE CONSTRAINT user_email FOR (u:User) REQUIRE (u.email, u.tenant) IS UNIQUE
CREATE CONSTRAINT FOR (u:User) REQUIRE u.id IS NOT NULL
DROP CONSTRAINT user_email
SHOW CONSTRAINTS
```

* A uniqueness constraint also creates the index that enforces it, and the optimizer uses that
  index for lookups. Two nodes with the same non-null values for the constrained properties are
  refused; a node missing one of them is not constrained (use `IS NOT NULL` as well to require it).
* Creating a constraint checks the existing data first and fails, changing nothing, if it already
  has violations.
* Constraints are checked at the **end of each statement**, so `SET a.id = b.id, b.id = a.id`
  (a swap) is fine, and again at commit. A violation fails the statement with
  `ConstraintValidationFailed` (`Neo.ClientError.Schema.ConstraintValidationFailed` over Bolt) and
  changes nothing.
* If you already have an equivalent index when you add a uniqueness constraint, the constraint
  builds its own; drop the redundant index.

Schema commands (`CREATE`/`DROP` of indexes and constraints) need the **admin** role over Bolt
(`Neo.ClientError.Security.Forbidden` otherwise); `SHOW` is open to every role. They run in a write
transaction and roll back with it.

## Reading a plan: `EXPLAIN` and `PROFILE`

```cypher
EXPLAIN MATCH (p:Person)-[:LIVES_IN]->(c:City {name: 'city7'}) RETURN count(p) AS residents
```

```text
Operator                                                     Est. rows
Project(1)                                                         1.0
  Aggregate(keys=0, aggs=1)                                        1.0
    ExpandAll[tuple](c)-[$2:LIVES_IN]<-(p:Person)                  100
      Filter                                                       1.0
        NodeIndexSeek(c:City USING City_name_range [1 eq])         1.0
          Unit                                                     1.0
```

Read it bottom-up: find the city through the index, then walk `LIVES_IN` *backwards* to the
people. The query was written the other way round. `Est. rows` is what the optimizer expects each
operator to produce. `[tuple]` marks an expansion run row by row (small frontier) rather than
through a matrix product. The `Filter` above a seek re-checks the predicates the seek came from.

`PROFILE` runs the statement, returns its rows and adds what each operator actually did:

```text
Operator                                                   Est. rows        Rows     DB hits   Time (ms)
Project(1)                                                       1.0           1           0       0.001
  Filter                                                         1.0           1           0       0.002
    NodeIndexSeek(p:Person USING Person_id_range [1 eq])         1.0           1           2       0.004
      Unit                                                       1.0           1           0       0.000
```

*DB hits* count nodes scanned, relationships visited and index entries read; *Time* excludes the
operator's inputs. Compare `Est. rows` with `Rows`: a large gap is why an optimizer picks a bad
plan, and a reason to look at your statistics. `PROFILE` of an *updating* statement shows
estimates only.

From Rust, `QueryResult::plan()` returns the tree (`PlanNode`) and `Database::explain(query)` the
text. Over Bolt the plan arrives as `summary.plan` (for `EXPLAIN`) or `summary.profile` (for
`PROFILE`), in the shape the Neo4j drivers expose:

```python
summary = session.run("EXPLAIN MATCH (p:Person {id: $id}) RETURN p", id=1).consume()
print(summary.plan["operatorType"], summary.plan["args"]["EstimatedRows"])
```

## Plans follow the data

The optimizer reads statistics: how many nodes carry each label, how many relationships each type
has and between which labels, and for each indexed-or-filtered property the fraction of nodes
with a value, the number of distinct values and a histogram of numbers. Counts are exact; the rest
is sampled on first use and refreshed when the data has drifted by about a quarter. After a bulk
load you can call `Database::analyze()` to refresh everything at once.

The same query can therefore have different plans on different data: with many `A` and few `B`,
`MATCH (a:A)-[:R]->(b:B)` starts at `B`; with few `A` and many `B` it starts at `A`.

## The plan cache and parameters

Plans are cached by query text and reused until the schema changes (an index or constraint was
added or dropped) or the data moves enough to change the estimates. `Database::plan_cache_stats()`
reports hits, misses and replans.

Use parameters (`$id`) for values that change, as every driver does. For convenience CactusDB also
treats most *literals* in `MATCH`/`WHERE`/`MERGE`/`CREATE`/`SET` as parameters when sharing plans, so
`WHERE n.id = 5` and `WHERE n.id = 6` use one plan (not in `RETURN`/`WITH` items, `ORDER BY`,
`SKIP`/`LIMIT`, or variable-length bounds, which affect result columns or meaning). One consequence:
a plan chosen for a parameter cannot look at the value to estimate how selective it is. It uses the
average. If that matters, `Config::parameterize_literals = false` plans with the literal.

## Limits

Indexes and constraints apply to node properties; relationship property indexes (for example the
`amount` of a `TRANSFER`) are not supported yet. There is no index that returns nodes in order to
avoid a sort, and no text, spatial or vector index (planned for later releases).
