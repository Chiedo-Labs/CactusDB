//! Round trip: `parse(to_cypher(parse(q)))` has the same tree as `parse(q)` (spans aside).
//! Checked on a curated query set, on every query of `tests/data/queries.txt`, and with
//! property-based generation of random expressions.

use cactusdb_cypher::*;
use proptest::prelude::*;

fn queries() -> Vec<String> {
    include_str!("data/queries.txt")
        .split("\n@@@\n")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn check(src: &str) {
    let a = parse(src).unwrap_or_else(|e| panic!("{src}\n{}", e.render(src)));
    let printed = to_cypher(&a);
    let b =
        parse(&printed).unwrap_or_else(|e| panic!("{src}\n=>\n{printed}\n{}", e.render(&printed)));
    assert_eq!(
        structural_debug(&a),
        structural_debug(&b),
        "round trip changed the tree\n{src}\n=>\n{printed}"
    );
    // Printing is idempotent.
    assert_eq!(printed, to_cypher(&b));
}

#[test]
fn curated_queries_round_trip() {
    let qs = queries();
    assert!(qs.len() > 40);
    for q in &qs {
        check(q);
    }
}

#[test]
fn tricky_expressions_round_trip() {
    for e in [
        "(a < b) = c",
        "a < b < c",
        "(a < b < c) IN d",
        "a IN b < c",
        "(a IN b) IN c",
        "a IS NULL = b",
        "NOT (a = b)",
        "NOT a = b",
        "(NOT a) = b",
        "-(-1)",
        "- -1",
        "-(2 ^ 2)",
        "(-2) ^ 2",
        "2 ^ (3 ^ 2)",
        "(a + b) * c - (d - e)",
        "a - (b - c)",
        "(a OR b) AND c",
        "a OR (b AND c)",
        "(a XOR b) XOR c",
        "a XOR (b XOR c)",
        "(n:Label).prop",
        "(a + b).c",
        "(a[0])[1]",
        "[1, 2][0]",
        "{a: 1}.a",
        "a.b.c[0][1..2]",
        "(CASE WHEN a THEN b END).c",
        "NOT (a)-->(b)",
        "x IN [y IN z | y]",
        "'it\\'s' + \"q\\\"\"",
        "'\\n\\t\\\\'",
        "-9223372036854775808",
        "- 9223372036854775807",
        "0.1 + 1e-7 + 1e300",
        "`select` + `a b` + `x``y`",
        "n.`weird key`",
        "$`odd` + $0 + $name",
        "a.match + a.end + a.null",
        "f(DISTINCT a, b)",
        "count(*) + count(DISTINCT x)",
    ] {
        let a = parse_expression(e).unwrap_or_else(|er| panic!("{e}: {er}"));
        let printed = expr_to_cypher(&a);
        let b = parse_expression(&printed).unwrap_or_else(|er| panic!("{e} => {printed}: {er}"));
        let dbg = |x: &Expr| {
            let q = parse(&format!("RETURN {}", expr_to_cypher(x))).unwrap();
            structural_debug(&q)
        };
        assert_eq!(dbg(&a), dbg(&b), "{e} => {printed}");
        assert_eq!(a.to_string(), b.to_string(), "{e} => {printed}");
    }
}

/// Random expression source text. The generator produces *text*, not trees, so it also exercises
/// the parser on arbitrary combinations of operators, parentheses and postfix forms.
fn expr_strategy() -> impl Strategy<Value = String> {
    let leaf = prop_oneof![
        Just("a".to_string()),
        Just("b.c".to_string()),
        Just("1".to_string()),
        Just("2.5".to_string()),
        Just("'s'".to_string()),
        Just("true".to_string()),
        Just("null".to_string()),
        Just("$p".to_string()),
        Just("[]".to_string()),
        Just("{k: 1}".to_string()),
        Just("n:L".to_string()),
        Just("count(*)".to_string()),
    ];
    leaf.prop_recursive(5, 48, 4, |inner| {
        prop_oneof![
            (
                inner.clone(),
                prop::sample::select(vec![
                    "+",
                    "-",
                    "*",
                    "/",
                    "%",
                    "^",
                    "=",
                    "<>",
                    "<",
                    "<=",
                    ">",
                    ">=",
                    "AND",
                    "OR",
                    "XOR",
                    "IN",
                    "STARTS WITH",
                    "ENDS WITH",
                    "CONTAINS",
                    "=~",
                ]),
                inner.clone()
            )
                .prop_map(|(a, op, b)| format!("{a} {op} {b}")),
            (inner.clone(), inner.clone(), inner.clone())
                .prop_map(|(a, b, c)| format!("{a} < {b} <= {c}")),
            inner.clone().prop_map(|a| format!("({a})")),
            inner.clone().prop_map(|a| format!("NOT {a}")),
            inner.clone().prop_map(|a| format!("-{a}")),
            inner.clone().prop_map(|a| format!("{a} IS NULL")),
            inner.clone().prop_map(|a| format!("{a} IS NOT NULL")),
            inner.clone().prop_map(|a| format!("({a}).key")),
            inner.clone().prop_map(|a| format!("({a})[0]")),
            inner.clone().prop_map(|a| format!("({a})[1..]")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("f({a}, {b})")),
            (inner.clone(), inner.clone(), inner.clone())
                .prop_map(|(a, b, c)| format!("CASE WHEN {a} THEN {b} ELSE {c} END")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("[x IN {a} WHERE x | {b}]")),
            inner.clone().prop_map(|a| format!("all(x IN {a} WHERE x)")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("[{a}, {b}]")),
            inner.prop_map(|a| format!("{{k: {a}}}")),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1500, ..ProptestConfig::default() })]

    #[test]
    fn random_expressions_round_trip(src in expr_strategy()) {
        let Ok(a) = parse_expression(&src) else { return Ok(()); };
        let printed = expr_to_cypher(&a);
        let b = parse_expression(&printed)
            .map_err(|e| TestCaseError::fail(format!("{src} => {printed}: {e}")))?;
        let wrap = |x: &Expr| structural_debug(&parse(&format!("RETURN {}", expr_to_cypher(x))).unwrap());
        prop_assert_eq!(wrap(&a), wrap(&b), "{} => {}", src, printed);
        // Idempotent printing and equal canonical form.
        prop_assert_eq!(&printed, &expr_to_cypher(&b));
        prop_assert_eq!(a.to_string(), b.to_string());
    }

    #[test]
    fn analysis_never_panics_on_random_expressions(src in expr_strategy()) {
        if let Ok(q) = parse(&format!("MATCH (n) WITH n, 1 AS a RETURN {src} AS r")) {
            let _ = analyze(&q, &AnalyzeOptions::default());
        }
    }
}
