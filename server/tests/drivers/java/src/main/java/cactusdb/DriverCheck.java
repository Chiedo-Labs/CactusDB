package cactusdb;

import java.util.Map;
import org.neo4j.driver.AuthTokens;
import org.neo4j.driver.Driver;
import org.neo4j.driver.GraphDatabase;
import org.neo4j.driver.Session;
import org.neo4j.driver.exceptions.AuthenticationException;
import org.neo4j.driver.exceptions.ClientException;

/** Conformance check: the official Neo4j Java driver against a running CactusDB server. */
public final class DriverCheck {
    private static void ok(boolean cond, String what) {
        if (!cond) {
            System.out.println("FAILED: " + what);
            System.exit(1);
        }
        System.out.println("ok: " + what);
    }

    public static void main(String[] args) {
        try (Driver driver = GraphDatabase.driver("bolt://" + args[0], AuthTokens.basic("admin", args[1]))) {
            driver.verifyConnectivity();
            ok(true, "verify connectivity");
            try (Session s = driver.session()) {
                var r = s.run("CREATE (a:JavaPerson {name: $n}) RETURN a.name AS name", Map.of("n", "Al"));
                ok(r.single().get("name").asString().equals("Al"), "write query");
                ok(r.consume().counters().nodesCreated() == 1, "summary counters");
                try (var tx = s.beginTransaction()) {
                    tx.run("CREATE (:JavaRolledBack)");
                    tx.rollback();
                }
                ok(s.run("MATCH (n:JavaRolledBack) RETURN count(n) AS c").single().get("c").asLong() == 0, "rollback");
                long c = s.executeWrite(tx -> tx.run("MATCH (n:JavaPerson) RETURN count(n) AS c").single().get("c").asLong());
                ok(c == 1, "executeWrite");
            }
            try (Session s = driver.session()) {
                s.run("RETRUN 1").consume();
                ok(false, "syntax error expected");
            } catch (ClientException e) {
                ok(e.code().equals("Neo.ClientError.Statement.SyntaxError"), "syntax error code");
            }
        }
        try (Driver bad = GraphDatabase.driver("bolt://" + args[0], AuthTokens.basic("admin", "wrong"))) {
            bad.verifyConnectivity();
            ok(false, "bad password must fail");
        } catch (AuthenticationException e) {
            ok(true, "bad password is AuthenticationException");
        }
    }
}
