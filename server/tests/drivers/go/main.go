// Conformance check: the official Neo4j Go driver against a running CactusDB server.
// Usage: go run . HOST:PORT ADMIN_PASSWORD
package main

import (
	"context"
	"fmt"
	"os"

	"github.com/neo4j/neo4j-go-driver/v5/neo4j"
)

func must(err error, what string) {
	if err != nil {
		fmt.Printf("FAILED: %s: %v\n", what, err)
		os.Exit(1)
	}
	fmt.Println("ok:", what)
}

func main() {
	ctx := context.Background()
	driver, err := neo4j.NewDriverWithContext("bolt://"+os.Args[1], neo4j.BasicAuth("admin", os.Args[2], ""))
	must(err, "create driver")
	defer driver.Close(ctx)
	must(driver.VerifyConnectivity(ctx), "verify connectivity")

	res, err := neo4j.ExecuteQuery(ctx, driver,
		"CREATE (a:GoPerson {name: $n})-[:KNOWS]->(:GoPerson {name: 'Bo'}) RETURN a.name AS name",
		map[string]any{"n": "Al"}, neo4j.EagerResultTransformer)
	must(err, "write query")
	if res.Records[0].Values[0] != "Al" || res.Summary.Counters().NodesCreated() != 2 {
		must(fmt.Errorf("unexpected result %v", res.Records), "write query result")
	}

	session := driver.NewSession(ctx, neo4j.SessionConfig{})
	defer session.Close(ctx)
	tx, err := session.BeginTransaction(ctx)
	must(err, "begin")
	_, err = tx.Run(ctx, "CREATE (:GoRolledBack)", nil)
	must(err, "run in transaction")
	must(tx.Rollback(ctx), "rollback")
	r, err := session.Run(ctx, "MATCH (n:GoRolledBack) RETURN count(n) AS c", nil)
	must(err, "count after rollback")
	rec, err := r.Single(ctx)
	must(err, "single")
	if c, _ := rec.Get("c"); c.(int64) != 0 {
		must(fmt.Errorf("count %v", c), "rollback left no trace")
	}

	_, err = neo4j.ExecuteQuery(ctx, driver, "RETRUN 1", nil, neo4j.EagerResultTransformer)
	if err == nil {
		must(fmt.Errorf("no error"), "syntax error expected")
	}
	fmt.Println("ok: syntax error reported:", err != nil)

	bad, _ := neo4j.NewDriverWithContext("bolt://"+os.Args[1], neo4j.BasicAuth("admin", "wrong", ""))
	defer bad.Close(ctx)
	if bad.VerifyConnectivity(ctx) == nil {
		must(fmt.Errorf("connected with a bad password"), "bad password must fail")
	}
	fmt.Println("ok: bad password refused")
}
