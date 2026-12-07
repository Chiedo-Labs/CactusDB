"""Conformance check: the official Neo4j Python driver against a running CactusDB server.

Usage: driver_check.py HOST:PORT ADMIN_PASSWORD [--ca-file PEM]

Needs `pip install -r requirements.txt`. Exits non-zero on the first failed check.
"""
import datetime
import sys

import neo4j
from neo4j import GraphDatabase, basic_auth
from neo4j.exceptions import AuthError, CypherSyntaxError, ClientError, Forbidden
from neo4j.time import Date, DateTime, Duration
from neo4j.spatial import CartesianPoint

hostport, admin_pw = sys.argv[1], sys.argv[2]
ca_file = sys.argv[sys.argv.index("--ca-file") + 1] if "--ca-file" in sys.argv else None
scheme = "bolt"
kwargs = {}
if ca_file:
    from neo4j import TrustCustomCAs
    kwargs["encrypted"] = True
    kwargs["trusted_certificates"] = TrustCustomCAs(ca_file)

checks = 0


def check(cond, what):
    global checks
    checks += 1
    if not cond:
        print(f"FAILED: {what}")
        sys.exit(1)
    print(f"ok: {what}")


driver = GraphDatabase.driver(f"{scheme}://{hostport}", auth=basic_auth("admin", admin_pw), **kwargs)
driver.verify_connectivity()
check(True, f"verify_connectivity" + (" over TLS" if ca_file else ""))

# --- queries and summaries
records, summary, keys = driver.execute_query(
    "CREATE (a:Person {name: $n, age: $a})-[:KNOWS {since: 2020}]->(b:Person {name: 'Bo'}) RETURN a, b.name AS other",
    n="Al", a=41,
)
check(keys == ["a", "other"] and records[0]["other"] == "Bo", "write query returns records and keys")
node = records[0]["a"]
check(set(node.labels) == {"Person"} and node["name"] == "Al" and node["age"] == 41, "node maps to neo4j.graph.Node")
check(summary.counters.nodes_created == 2 and summary.counters.relationships_created == 1, "summary counters")
check(summary.query_type == "w", "query type is write")

records, summary, _ = driver.execute_query("MATCH p = (:Person {name:'Al'})-[r:KNOWS]->(:Person) RETURN p, r")
p, r = records[0]["p"], records[0]["r"]
check(len(p.nodes) == 2 and len(p.relationships) == 1 and p.relationships[0].type == "KNOWS", "path round-trips")
check(r.type == "KNOWS" and r["since"] == 2020 and r.start_node["name"] == "Al", "relationship maps with endpoints")
check(summary.query_type == "r", "query type is read")

# --- value types
vals, _, _ = driver.execute_query(
    "RETURN $d AS d, $dt AS dt, $dur AS dur, $pt AS pt, $l AS l, $m AS m, $f AS f, $n AS n",
    d=Date(2024, 2, 29),
    dt=DateTime(2024, 2, 29, 12, 30, 15, 123456789, tzinfo=datetime.timezone(datetime.timedelta(hours=2))),
    dur=Duration(months=14, days=3, seconds=5, nanoseconds=7),
    pt=CartesianPoint((1.5, 2.5)),
    l=[1, "x", None, [2.5]], m={"k": {"z": True}}, f=2.5, n=None,
)
row = vals[0]
check(row["d"] == Date(2024, 2, 29), "date")
check(row["dt"].to_native() == datetime.datetime(2024, 2, 29, 12, 30, 15, 123456, tzinfo=datetime.timezone(datetime.timedelta(hours=2))), "datetime with offset")
check(row["dur"] == Duration(months=14, days=3, seconds=5, nanoseconds=7), "duration")
check(tuple(row["pt"]) == (1.5, 2.5), "point")
check(row["l"] == [1, "x", None, [2.5]] and row["m"] == {"k": {"z": True}} and row["f"] == 2.5 and row["n"] is None, "lists, maps, floats, null")
big, _, _ = driver.execute_query("RETURN $i AS i", i=-(2**63))
check(big[0]["i"] == -(2**63), "i64 minimum")

# --- sessions, managed and explicit transactions, streaming
with driver.session(fetch_size=7) as s:
    n = 0
    for rec in s.run("UNWIND range(1, 100) AS i RETURN i"):
        n += rec["i"]
    check(n == 5050, "streaming with fetch_size=7 pulls in batches")

    def work(tx):
        tx.run("CREATE (:Managed {v: 1})").consume()
        return tx.run("MATCH (m:Managed) RETURN count(m) AS c").single()["c"]

    check(s.execute_write(work) == 1, "execute_write")
    check(s.execute_read(lambda tx: tx.run("MATCH (m:Managed) RETURN count(m) AS c").single()["c"]) == 1, "execute_read")

    tx = s.begin_transaction()
    tx.run("CREATE (:Rolled)").consume()
    tx.rollback()
    check(s.run("MATCH (r:Rolled) RETURN count(r) AS c").single()["c"] == 0, "explicit rollback")
    tx = s.begin_transaction()
    tx.run("CREATE (:Committed)").consume()
    tx.commit()
    check(s.run("MATCH (r:Committed) RETURN count(r) AS c").single()["c"] == 1, "explicit commit")
    check(s.last_bookmarks() is not None, "bookmarks are returned")

with driver.session(default_access_mode=neo4j.READ_ACCESS) as s:
    try:
        s.run("CREATE (:Nope)").consume()
        check(False, "a write in a read session must fail")
    except ClientError as e:
        check("ReadOnly" in e.code or "AccessMode" in e.code, "write in a read session is refused")

# --- errors
try:
    driver.execute_query("RETRUN 1")
    check(False, "syntax error expected")
except CypherSyntaxError:
    check(True, "syntax errors are CypherSyntaxError")
check(driver.execute_query("RETURN 1 AS x")[0][0]["x"] == 1, "the pool survives an error")

try:
    bad = GraphDatabase.driver(f"{scheme}://{hostport}", auth=basic_auth("admin", "wrong"), **kwargs)
    bad.verify_connectivity()
    check(False, "bad password must fail")
except AuthError:
    check(True, "a bad password is AuthError")

# --- concurrency through the pool
import concurrent.futures as cf


def worker(i):
    d, _, _ = driver.execute_query("CREATE (c:Conc {i: $i}) RETURN c.i AS i", i=i)
    return d[0]["i"]


with cf.ThreadPoolExecutor(8) as ex:
    got = sorted(ex.map(worker, range(40)))
check(got == list(range(40)), "40 concurrent writes through the pool")
check(driver.execute_query("MATCH (c:Conc) RETURN count(c) AS c")[0][0]["c"] == 40, "all concurrent writes are visible")

# --- the routing scheme against a single server
if not ca_file:
    rd = GraphDatabase.driver(f"neo4j://{hostport}", auth=basic_auth("admin", admin_pw))
    rd.verify_connectivity()
    check(rd.execute_query("RETURN 1 AS x")[0][0]["x"] == 1, "neo4j:// routing driver works")
    rd.close()

# --- roles
try:
    ro = GraphDatabase.driver(f"{scheme}://{hostport}", auth=basic_auth("reader", "reader-password"), **kwargs)
    check(ro.execute_query("RETURN 1 AS x")[0][0]["x"] == 1, "read-only user can read")
    try:
        ro.execute_query("CREATE (:Denied)")
        check(False, "read-only user must not write")
    except Forbidden:
        check(True, "read-only user is Forbidden from writing")
    ro.close()
except AuthError:
    print("note: no `reader` user configured; skipping role checks")

driver.close()
print(f"{checks} checks passed")
