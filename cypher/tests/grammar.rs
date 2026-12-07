//! Grammar coverage: every clause and expression form of openCypher 9 parses, and the structure
//! is what the grammar says it should be.

use cactusdb_cypher::*;

fn q(src: &str) -> Query {
    parse(src).unwrap_or_else(|e| panic!("{src}\n{}", e.render(src)))
}

fn e(src: &str) -> Expr {
    parse_expression(src).unwrap_or_else(|e| panic!("{src}: {e}"))
}

fn canon(src: &str) -> String {
    e(src).to_string()
}

#[test]
fn every_clause_parses() {
    for src in [
        "MATCH (n) RETURN n",
        "OPTIONAL MATCH (n:Person {name: 'a'}) WHERE n.age > 3 RETURN n",
        "UNWIND [1, 2, 3] AS x RETURN x",
        "CREATE (a:A {k: 1})-[:R {w: 2}]->(b:B)",
        "MERGE (n:N {id: 1}) ON CREATE SET n.new = true ON MATCH SET n.seen = n.seen + 1",
        "MATCH (n) SET n.a = 1, n = {b: 2}, n += {c: 3}, n:Extra:More",
        "MATCH (n) REMOVE n:Old, n.prop",
        "MATCH (n) DETACH DELETE n",
        "MATCH (n) DELETE n",
        "MATCH (n) WITH n AS m, count(*) AS c WHERE c > 1 RETURN m",
        "MATCH (n) WITH * RETURN *",
        "MATCH (n) RETURN DISTINCT n.x AS x ORDER BY x DESC, n.y ASC SKIP 1 LIMIT 2",
        "CALL db.labels()",
        "CALL db.labels",
        "CALL a.b.c(1, 'x') YIELD out AS o, other WHERE o > 1 RETURN o",
        "CALL a.b() YIELD *",
        "RETURN 1 AS a UNION RETURN 2 AS a",
        "RETURN 1 AS a UNION ALL RETURN 2 AS a UNION ALL RETURN 3 AS a",
        "RETURN 1;",
    ] {
        q(src);
    }
}

#[test]
fn patterns() {
    let m = |s: &str| match &q(s).clauses[0] {
        Clause::Match(m) => m.clone(),
        c => panic!("{c:?}"),
    };
    let p = m("MATCH p = (a:A:B {x: 1})<-[r:T|U*2..5 {w: 1}]-(b)--(c)-->(d)<--(e)<-->(f) RETURN p");
    let part = &p.pattern.parts[0];
    assert_eq!(part.variable.as_ref().unwrap().name, "p");
    assert_eq!(part.start.labels.len(), 2);
    let dirs: Vec<_> = part.steps.iter().map(|(r, _)| r.direction).collect();
    assert_eq!(
        dirs,
        [
            Direction::Incoming,
            Direction::Undirected,
            Direction::Outgoing,
            Direction::Incoming,
            Direction::Both
        ]
    );
    let (r, _) = &part.steps[0];
    assert_eq!(r.types.len(), 2);
    let len = r.length.unwrap();
    assert_eq!((len.min, len.max, len.exact), (Some(2), Some(5), false));

    let ranges = |s: &str| {
        let m = m(s);
        let l = m.pattern.parts[0].steps[0].0.length.unwrap();
        (l.min, l.max, l.exact)
    };
    assert_eq!(ranges("MATCH (a)-[*]-(b) RETURN a"), (None, None, false));
    assert_eq!(
        ranges("MATCH (a)-[*3]-(b) RETURN a"),
        (Some(3), Some(3), true)
    );
    assert_eq!(
        ranges("MATCH (a)-[*..4]-(b) RETURN a"),
        (None, Some(4), false)
    );
    assert_eq!(
        ranges("MATCH (a)-[*2..]-(b) RETURN a"),
        (Some(2), None, false)
    );
    assert_eq!(
        ranges("MATCH (a)-[:T*0..1]-(b) RETURN a"),
        (Some(0), Some(1), false)
    );

    let sp = m("MATCH p = shortestPath((a)-[*]-(b)) RETURN p");
    assert_eq!(sp.pattern.parts[0].mode, Some(PathMode::Shortest));
    let all = m("MATCH allShortestPaths((a)-[*]-(b)) RETURN 1");
    assert_eq!(all.pattern.parts[0].mode, Some(PathMode::AllShortest));

    // legacy `|:` separator, anonymous parts, parameters as property maps
    assert_eq!(
        m("MATCH ()-[:A|:B]->() RETURN 1").pattern.parts[0].steps[0]
            .0
            .types
            .len(),
        2
    );
    assert!(parse("CREATE (n $props)").is_ok());
    // reserved words are fine as labels, types and keys
    assert!(parse("MATCH (n:Match)-[:Return]->(m {order: 1}) RETURN n.end").is_ok());
}

#[test]
fn precedence_and_associativity() {
    assert_eq!(canon("1 + 2 * 3"), "(1 + (2 * 3))");
    assert_eq!(canon("1 - 2 - 3"), "((1 - 2) - 3)");
    assert_eq!(canon("2 ^ 3 ^ 2"), "((2 ^ 3) ^ 2)");
    assert_eq!(canon("-2 ^ 2"), "((-2) ^ 2)");
    assert_eq!(canon("a OR b XOR c AND d"), "(a OR (b XOR (c AND d)))");
    assert_eq!(canon("NOT a AND b"), "((NOT a) AND b)");
    assert_eq!(canon("NOT a = b"), "(NOT (a = b))");
    assert_eq!(canon("a + b IS NULL"), "((a + b) IS NULL)");
    assert_eq!(canon("a IN [1] AND b"), "((a IN [1]) AND b)");
    assert_eq!(canon("n.a.b[0].c"), "n.a.b[0].c");
    assert_eq!(
        canon("a STARTS WITH 'x' OR b ENDS WITH 'y'"),
        "((a STARTS WITH 'x') OR (b ENDS WITH 'y'))"
    );
    assert_eq!(canon("a =~ 'x.*'"), "(a =~ 'x.*')");
}

#[test]
fn chained_comparisons_are_one_node() {
    let x = e("1 < 2 <= 3 <> 4");
    let ExprKind::Chain { operands, ops } = x.kind else {
        panic!("{x:?}")
    };
    assert_eq!(operands.len(), 4);
    assert_eq!(ops, [BinaryOp::Lt, BinaryOp::Le, BinaryOp::Ne]);
    // A single comparison stays a plain binary node.
    assert!(matches!(
        e("1 < 2").kind,
        ExprKind::Binary(BinaryOp::Lt, ..)
    ));
    // The string, list and null predicates bind tighter than the comparison operators
    // (openCypher grammar; TCK Precedence1): `a < b IN c` is `a < (b IN c)`.
    let ExprKind::Binary(BinaryOp::Lt, _, rhs) = e("a < b IN c").kind else {
        panic!("comparison expected at the root")
    };
    assert!(matches!(rhs.kind, ExprKind::Binary(BinaryOp::In, ..)));
    let ExprKind::Binary(BinaryOp::Eq, _, rhs) = e("a = b IS NULL").kind else {
        panic!("comparison expected at the root")
    };
    assert!(matches!(rhs.kind, ExprKind::IsNull { .. }));
    assert_eq!(canon("a < b IN c"), "(a < (b IN c))");
}

#[test]
fn expression_forms() {
    for src in [
        "null",
        "true",
        "false",
        "42",
        "0x1F",
        "0o17",
        "017",
        "1.5",
        ".5",
        "1e10",
        "1.5E-3",
        "\"q\"",
        "'\\u00e9\\n\\t'",
        "$p",
        "$0",
        "$`odd name`",
        "`weird var`",
        "[1, 'a', [2]]",
        "{a: 1, b: {c: [2]}}",
        "{}",
        "[]",
        "xs[0]",
        "xs[1..3]",
        "xs[..3]",
        "xs[1..]",
        "xs[..]",
        "m.key",
        "m['key']",
        "n:Person",
        "n:A:B",
        "NOT x",
        "-x",
        "+x",
        "- -x",
        "x IS NULL",
        "x IS NOT NULL",
        "x IN y",
        "a STARTS WITH b",
        "a ENDS WITH b",
        "a CONTAINS b",
        "a =~ b",
        "count(*)",
        "count(DISTINCT x)",
        "toString(1)",
        "date.truncate('year', d)",
        "CASE WHEN a THEN 1 END",
        "CASE x WHEN 1 THEN 'a' WHEN 2 THEN 'b' ELSE 'c' END",
        "[x IN xs]",
        "[x IN xs WHERE x > 1]",
        "[x IN xs | x * 2]",
        "[x IN xs WHERE x > 1 | x * 2]",
        "[(a)-[:R]->(b) | b.name]",
        "[p = (a)-->(b) WHERE b.x > 1 | p]",
        "all(x IN xs WHERE x > 0)",
        "any(x IN xs WHERE x)",
        "none(x IN xs WHERE x)",
        "single(x IN xs WHERE x = 1)",
        "reduce(s = 0, x IN xs | s + x)",
        "(a)-[:R]->(b)",
        "NOT (a)--(b)",
        "shortestPath((a)-[*]-(b))",
        "EXISTS { (a)-[:R]->(b) }",
        "EXISTS { (a)-->(b) WHERE b.x > 1 }",
        "EXISTS { MATCH (a)-->(b) RETURN b }",
        "exists(n.prop)",
        "(1 + 2) * 3",
        "((a))",
    ] {
        e(src);
    }
}

#[test]
fn integer_literals() {
    assert_eq!(
        e("-9223372036854775808").kind,
        ExprKind::Literal(Literal::Int(i64::MIN))
    );
    assert_eq!(
        e("9223372036854775807").kind,
        ExprKind::Literal(Literal::Int(i64::MAX))
    );
    assert_eq!(e("0xff").kind, ExprKind::Literal(Literal::Int(255)));
    assert_eq!(e("0o17").kind, ExprKind::Literal(Literal::Int(15)));
    assert_eq!(
        e("-0x8000000000000000").kind,
        ExprKind::Literal(Literal::Int(i64::MIN))
    );
    for bad in [
        "9223372036854775808",
        "-9223372036854775809",
        "0x10000000000000000",
        "-0x8000000000000001",
    ] {
        assert_eq!(
            parse_expression(bad).unwrap_err().class,
            ErrorClass::IntegerOverflow,
            "{bad}"
        );
    }
    assert_eq!(
        parse_expression("1.34E999").unwrap_err().class,
        ErrorClass::FloatingPointOverflow
    );
}

#[test]
fn keywords_are_case_insensitive_and_identifiers_are_not() {
    let a = q("match (N) where N.x = 1 return N");
    let b = q("MATCH (N) WHERE N.x = 1 RETURN N");
    assert_eq!(structural_debug(&a), structural_debug(&b));
    let c = q("MATCH (n) RETURN N");
    assert_ne!(
        structural_debug(&c),
        structural_debug(&q("MATCH (n) RETURN n"))
    );
}

#[test]
fn comments_whitespace_and_quoting() {
    q("MATCH (n) // trailing\n/* block */ RETURN n /* c */ ;");
    q("MATCH (`a b`:`My Label`) RETURN `a b`.`odd key`");
    q("MATCH (n)\u{a0}RETURN\u{2003}n");
    assert_eq!(e("`a``b`").kind, ExprKind::Variable("a`b".to_string()));
    assert_eq!(
        e("'\\U0001F600'").kind,
        ExprKind::Literal(Literal::String("\u{1F600}".to_string()))
    );
    assert!(parse("MATCH (n) RETURN n /* unterminated").is_err());
}

#[test]
fn spans_cover_the_source_text() {
    let src = "MATCH (n:Person)-[r:KNOWS]->(m) WHERE n.age > 3 RETURN n.name AS name";
    let query = q(src);
    assert_eq!(query.span.slice(src), src);
    let Clause::Match(m) = &query.clauses[0] else {
        panic!()
    };
    assert_eq!(
        m.span.slice(src),
        "MATCH (n:Person)-[r:KNOWS]->(m) WHERE n.age > 3"
    );
    assert_eq!(m.pattern.parts[0].start.span.slice(src), "(n:Person)");
    assert_eq!(
        m.pattern.parts[0].steps[0].0.span.slice(src),
        "-[r:KNOWS]->"
    );
    assert_eq!(
        m.where_clause.as_ref().unwrap().span.slice(src),
        "n.age > 3"
    );
    let Clause::Return(r) = &query.clauses[1] else {
        panic!()
    };
    assert_eq!(r.items[0].span.slice(src), "n.name AS name");
    assert_eq!(r.items[0].expr.span.slice(src), "n.name");
}

#[test]
fn structure_rules() {
    for bad in [
        "MATCH (n)",
        "MATCH (n) WITH n",
        "RETURN 1 MATCH (n) RETURN n",
        "",
        "   ",
        "RETURN",
        "MATCH RETURN 1",
        "RETURN 1;;",
        "RETURN 1 RETURN 2",
    ] {
        assert!(parse(bad).is_err(), "{bad:?} should not parse");
    }
}

#[test]
fn deep_nesting_is_an_error_not_a_crash() {
    let n = 10_000;
    for src in [
        format!("RETURN {}1{}", "(".repeat(n), ")".repeat(n)),
        format!("RETURN {}1{}", "[".repeat(n), "]".repeat(n)),
        format!("RETURN {}1", "-".repeat(n)),
        format!("RETURN {}true", "NOT ".repeat(n)),
        format!("RETURN 1{}", " + 1".repeat(n)),
        format!("RETURN {}", "a.".repeat(n) + "b"),
        format!("RETURN {}1{}", "f(".repeat(n), ")".repeat(n)),
        format!(
            "RETURN {}",
            "CASE WHEN true THEN ".repeat(n) + "1" + &" END".repeat(n)
        ),
    ] {
        let r = parse(&src);
        if let Err(err) = r {
            assert_eq!(err.class, ErrorClass::UnexpectedSyntax);
        }
    }
    // Moderate depth is fine.
    assert!(parse(&format!("RETURN {}1{}", "(".repeat(12), ")".repeat(12))).is_ok());
    assert!(parse(&format!("RETURN 1{}", " + 1".repeat(400))).is_ok());
}
