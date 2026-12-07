// Conformance check: the official Neo4j JavaScript driver against a running CactusDB server.
// Usage: node driver_check.mjs HOST:PORT ADMIN_PASSWORD
import neo4j from "neo4j-driver";
import assert from "node:assert/strict";

const [hostport, adminPw] = process.argv.slice(2);
let checks = 0;
const check = (cond, what) => {
  assert.ok(cond, `FAILED: ${what}`);
  checks += 1;
  console.log(`ok: ${what}`);
};

for (const scheme of ["bolt", "neo4j"]) {
  const driver = neo4j.driver(`${scheme}://${hostport}`, neo4j.auth.basic("admin", adminPw));
  await driver.verifyConnectivity();
  check(true, `${scheme}:// connectivity`);

  const r = await driver.executeQuery(
    "CREATE (a:JsPerson {name: $n})-[:KNOWS]->(b:JsPerson {name: 'Bo'}) RETURN a, b.name AS other",
    { n: "Al" },
  );
  check(r.records[0].get("other") === "Bo", `${scheme}: write query`);
  check(r.records[0].get("a").labels[0] === "JsPerson", `${scheme}: node labels`);
  check(r.summary.counters.updates().nodesCreated === 2, `${scheme}: counters`);

  const v = await driver.executeQuery("RETURN $i AS i, $d AS d, $dt AS dt, $l AS l", {
    i: neo4j.int("9007199254740993"),
    d: new neo4j.types.Date(2024, 2, 29),
    dt: new neo4j.types.DateTime(2024, 2, 29, 12, 30, 15, 5, 7200),
    l: [1, "x", null],
  });
  const row = v.records[0];
  check(neo4j.isInt(row.get("i")) && row.get("i").toString() === "9007199254740993", `${scheme}: 64-bit integer is exact`);
  check(row.get("d").toString() === "2024-02-29", `${scheme}: date`);
  check(row.get("dt").toString().startsWith("2024-02-29T12:30:15"), `${scheme}: datetime`);
  check(row.get("l").length === 3 && row.get("l")[2] === null, `${scheme}: list with null`);

  const session = driver.session();
  const tx = session.beginTransaction();
  await tx.run("CREATE (:JsRolledBack)");
  await tx.rollback();
  const c = await session.run("MATCH (n:JsRolledBack) RETURN count(n) AS c");
  check(c.records[0].get("c").toNumber() === 0, `${scheme}: rollback`);
  const w = await session.executeWrite((t) => t.run("CREATE (:JsManaged) RETURN 1 AS x"));
  check(w.records.length === 1, `${scheme}: executeWrite`);
  await session.close();

  try {
    await driver.executeQuery("RETRUN 1");
    check(false, "syntax error expected");
  } catch (e) {
    check(e.code === "Neo.ClientError.Statement.SyntaxError", `${scheme}: syntax error code`);
  }
  await driver.close();
}

const bad = neo4j.driver(`bolt://${hostport}`, neo4j.auth.basic("admin", "wrong"));
try {
  await bad.verifyConnectivity();
  check(false, "bad password must fail");
} catch (e) {
  check(e.code === "Neo.ClientError.Security.Unauthorized", "bad password is Unauthorized");
}
await bad.close();
console.log(`${checks} checks passed`);
