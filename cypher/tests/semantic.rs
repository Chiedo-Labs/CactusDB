//! Semantic analysis: scoping, clause composition, types, aggregation, parameters, procedures.

use std::collections::BTreeSet;

use cactusdb_cypher::*;

fn opts() -> AnalyzeOptions {
    AnalyzeOptions::default()
}

fn ok(src: &str) -> Analysis {
    let q = parse(src).unwrap_or_else(|e| panic!("{src}\n{}", e.render(src)));
    analyze_with_source(&q, src, &opts()).unwrap_or_else(|e| panic!("{src}\n{}", e.render(src)))
}

fn class(src: &str) -> ErrorClass {
    class_with(src, &opts())
}

fn class_with(src: &str, o: &AnalyzeOptions) -> ErrorClass {
    let q = parse(src).unwrap_or_else(|e| panic!("{src}\n{}", e.render(src)));
    match analyze_with_source(&q, src, o) {
        Ok(_) => panic!("expected an error for: {src}"),
        Err(e) => e.class,
    }
}

#[test]
fn columns_names_and_types() {
    let a = ok("MATCH (n:P)-[r]->(m) RETURN n, r.x AS x, n.a + 1, count(*) AS c, [1, 2] AS l");
    assert_eq!(a.columns, ["n", "x", "n.a + 1", "c", "l"]);
    assert_eq!(a.column_types[0], "Node");
    assert_eq!(a.column_types[3], "Integer");
    assert_eq!(a.column_types[4], "List");
    assert!(a.read_only && a.aggregates);
    assert!(!ok("CREATE (n)").read_only);
    assert_eq!(ok("RETURN $b + $a").parameters, ["a", "b"]);
}

#[test]
fn scoping() {
    assert_eq!(class("RETURN x"), ErrorClass::UndefinedVariable);
    assert_eq!(
        class("MATCH (a) WITH a.x AS x RETURN a"),
        ErrorClass::UndefinedVariable
    );
    assert_eq!(
        class("MATCH (a) RETURN DISTINCT a.x AS x ORDER BY a.y"),
        ErrorClass::UndefinedVariable
    );
    ok("MATCH (a) RETURN a.x AS x ORDER BY a.y");
    ok("MATCH (a) WITH a.x AS x WHERE x > 1 RETURN x");
    ok("MATCH (a) RETURN [x IN [1, 2] WHERE x > a.y | x]");
    assert_eq!(
        class("RETURN [x IN [1] | x] AS l, x"),
        ErrorClass::UndefinedVariable
    );
    assert_eq!(
        class("UNWIND [1] AS a UNWIND [2] AS a RETURN a"),
        ErrorClass::VariableAlreadyBound
    );
}

#[test]
fn pattern_variable_rules() {
    assert_eq!(
        class("MATCH (a)-[r]->(b)-[r]->(c) RETURN a"),
        ErrorClass::RelationshipUniquenessViolation
    );
    assert_eq!(
        class("MATCH ()-[r]-() MATCH (r) RETURN r"),
        ErrorClass::VariableTypeConflict
    );
    assert_eq!(
        class("MATCH (a) MATCH ()-[a]-() RETURN a"),
        ErrorClass::VariableTypeConflict
    );
    assert_eq!(
        class("MATCH (a) CREATE (a)"),
        ErrorClass::VariableAlreadyBound
    );
    assert_eq!(
        class("MATCH (a) CREATE (a:L)-[:R]->()"),
        ErrorClass::VariableAlreadyBound
    );
    ok("MATCH (a) CREATE (a)-[:R]->(b)");
    ok("MATCH (a)-[r]->(b) MATCH (c)-[r]->(d) RETURN c");
    assert_eq!(
        class("MATCH p = (a) MATCH p = (b) RETURN p"),
        ErrorClass::VariableAlreadyBound
    );
    assert_eq!(
        class("MATCH (a) WHERE (a)-[:R]->(b) RETURN a"),
        ErrorClass::UndefinedVariable
    );
    ok("MATCH (a), (b) WHERE (a)-[:R]->(b) RETURN a");
}

#[test]
fn create_and_merge_restrictions() {
    assert_eq!(
        class("CREATE ()-[:A|B]->()"),
        ErrorClass::NoSingleRelationshipType
    );
    assert_eq!(
        class("CREATE ()-[]->()"),
        ErrorClass::NoSingleRelationshipType
    );
    assert_eq!(
        class("CREATE ()-[:R]-()"),
        ErrorClass::RequiresDirectedRelationship
    );
    assert_eq!(class("CREATE ()-[:R*2]->()"), ErrorClass::CreatingVarLength);
    assert_eq!(class("MERGE ()-[:R*2]->()"), ErrorClass::CreatingVarLength);
    assert_eq!(
        class("MATCH (n $p) RETURN n"),
        ErrorClass::InvalidParameterUse
    );
    assert_eq!(class("MERGE (n $p)"), ErrorClass::InvalidParameterUse);
    ok("CREATE (n $p)");
    assert_eq!(
        class("MATCH (n) DELETE n:Person"),
        ErrorClass::InvalidDelete
    );
    assert_eq!(
        class("MATCH (n) DELETE 1 + 1"),
        ErrorClass::InvalidArgumentType
    );
    assert_eq!(
        class("MERGE (n) ON CREATE SET x.a = 1"),
        ErrorClass::UndefinedVariable
    );
}

#[test]
fn projections() {
    assert_eq!(
        class("MATCH (a) WITH a.x RETURN 1"),
        ErrorClass::NoExpressionAlias
    );
    assert_eq!(
        class("MATCH (a) RETURN a.x AS v, a.y AS v"),
        ErrorClass::ColumnNameConflict
    );
    assert_eq!(class("MATCH () RETURN *"), ErrorClass::NoVariablesInScope);
    ok("MATCH () WITH * CREATE ()");
    assert_eq!(
        class("RETURN 1 AS a SKIP -1"),
        ErrorClass::NegativeIntegerArgument
    );
    assert_eq!(
        class("MATCH (n) RETURN n LIMIT n.c"),
        ErrorClass::NonConstantExpression
    );
    assert_eq!(class("RETURN 1 LIMIT 1.5"), ErrorClass::InvalidArgumentType);
    ok("RETURN 1 LIMIT $n");
    assert_eq!(
        class("RETURN 1 AS a UNION RETURN 2 AS b"),
        ErrorClass::DifferentColumnsInUnion
    );
    assert_eq!(
        class("RETURN 1 AS a UNION RETURN 2 AS a UNION ALL RETURN 3 AS a"),
        ErrorClass::InvalidClauseComposition
    );
    ok("RETURN 1 AS a, 2 AS b UNION RETURN 3 AS b, 4 AS a");
    assert_eq!(
        class("MATCH (n) WHERE EXISTS { CREATE (m) } RETURN n"),
        ErrorClass::InvalidClauseComposition
    );
    assert_eq!(
        class("CREATE (a) MATCH (b) RETURN b"),
        ErrorClass::UnexpectedSyntax
    );
}

#[test]
fn aggregation() {
    assert_eq!(
        class("MATCH (n) WHERE count(*) > 1 RETURN n"),
        ErrorClass::InvalidAggregation
    );
    assert_eq!(
        class("MATCH (n) RETURN n.x ORDER BY count(*)"),
        ErrorClass::InvalidAggregation
    );
    assert_eq!(
        class("UNWIND [count(*)] AS x RETURN x"),
        ErrorClass::InvalidAggregation
    );
    assert_eq!(
        class("RETURN count(count(*))"),
        ErrorClass::NestedAggregation
    );
    assert_eq!(
        class("MATCH (n) RETURN count(rand())"),
        ErrorClass::NonConstantExpression
    );
    assert_eq!(
        class("MATCH (n) RETURN n.a + count(*)"),
        ErrorClass::AmbiguousAggregationExpression
    );
    assert_eq!(
        class("MATCH (a), (b) RETURN a.x + b.x, a.x + b.x + count(*)"),
        ErrorClass::AmbiguousAggregationExpression
    );
    ok("MATCH (n) RETURN n.a, n.a + count(*)");
    ok("MATCH (n) RETURN n, n.a + count(*)");
    ok("MATCH (n) RETURN n.a AS a, count(*) AS c ORDER BY c DESC, a");
    ok("MATCH (n) WITH n.a AS a, collect(n) AS ns RETURN a, size(ns)");
    ok("MATCH (n) RETURN [x IN collect(n.a) | x * 2]");
    assert_eq!(
        class("RETURN [x IN [1, 2] | count(*)]"),
        ErrorClass::InvalidAggregation
    );
}

#[test]
fn types_and_null() {
    for bad in [
        "RETURN NOT 1",
        "RETURN 1 AND true",
        "RETURN 'a' % 2",
        "RETURN true - 1",
        "RETURN 1 IN 2",
        "WITH 1 AS x RETURN x.prop",
        "WITH [1] AS x RETURN x.prop",
        "MATCH p = () RETURN p.name",
        "MATCH (n) RETURN labels(1)",
        "MATCH (n)-[r]->() RETURN labels(r)",
        "MATCH p = () RETURN type(p)",
        "MATCH (n) WHERE n RETURN n",
        "MATCH (n) WHERE 1 RETURN n",
        "RETURN [x IN [1] WHERE x] AS l",
        "RETURN all(x IN ['a'] WHERE x % 2 = 0)",
        "RETURN size(5)",
        "RETURN toUpper(1)",
    ] {
        assert_eq!(class(bad), ErrorClass::InvalidArgumentType, "{bad}");
    }
    // `null` fits every type (three-valued logic is a run-time matter).
    for good in [
        "RETURN NOT null",
        "RETURN null AND 1 > 2",
        "RETURN null % 2",
        "RETURN null.prop",
        "RETURN null IN [1]",
        "RETURN 1 IN null",
        "RETURN size(null)",
        "RETURN toUpper(null)",
        "RETURN null[0]",
        "RETURN coalesce(null, 1) + 1",
        "RETURN CASE WHEN null THEN 1 END",
    ] {
        ok(good);
    }
    // Unknown (parameter / property) types never produce errors.
    ok("MATCH (n) RETURN NOT n.flag, n.a % 2, $p.x, size($l), n.a IN $l");
}

#[test]
fn functions() {
    assert_eq!(
        class("RETURN nosuchfunction(1)"),
        ErrorClass::UnknownFunction
    );
    assert_eq!(
        class("RETURN toLower()"),
        ErrorClass::InvalidNumberOfArguments
    );
    assert_eq!(
        class("RETURN toLower('a', 'b')"),
        ErrorClass::InvalidNumberOfArguments
    );
    assert_eq!(
        class("RETURN size((a)-->(b))"),
        ErrorClass::UnexpectedSyntax
    );
    let e = analyze(&parse("RETURN toLowr('X')").unwrap(), &opts()).unwrap_err();
    assert!(e.help.iter().any(|h| h.contains("toLower")), "{:?}", e.help);
    // user-registered functions
    let mut o = opts();
    o.functions.push(FunctionSig::scalar(
        "my.fn",
        1,
        Some(2),
        StaticType::Any,
        StaticType::Integer,
    ));
    let q = parse("RETURN my.fn(1) + 1 AS r").unwrap();
    assert_eq!(analyze(&q, &o).unwrap().columns, ["r"]);
    assert_eq!(
        class_with("RETURN my.fn()", &o),
        ErrorClass::InvalidNumberOfArguments
    );
    assert!(
        builtin_functions()
            .iter()
            .any(|f| f.name == "count" && f.aggregate)
    );
}

#[test]
fn parameters() {
    let supplied: BTreeSet<String> = ["a".to_string()].into();
    let mut o = opts();
    o.parameters = Some(supplied);
    assert_eq!(
        class_with("RETURN $a + $b", &o),
        ErrorClass::MissingParameter
    );
    let q = parse("RETURN $a").unwrap();
    assert!(analyze(&q, &o).is_ok());
}

#[test]
fn procedures() {
    let mut o = opts();
    o.procedures.push(ProcedureSig::new(
        "test.proc",
        vec![("in".into(), StaticType::Integer)],
        vec![("out".into(), StaticType::Integer)],
    ));
    o.procedures
        .push(ProcedureSig::new("test.void", vec![], vec![]));
    let run = |s: &str| {
        let q = parse(s).unwrap();
        analyze(&q, &o).map(|_| ()).map_err(|e| e.class)
    };
    assert_eq!(run("CALL nope.proc()"), Err(ErrorClass::ProcedureNotFound));
    assert_eq!(
        run("CALL test.proc()"),
        Err(ErrorClass::InvalidNumberOfArguments)
    );
    assert_eq!(
        run("CALL test.proc('x')"),
        Err(ErrorClass::InvalidArgumentType)
    );
    assert_eq!(
        run("CALL test.proc(1) YIELD nope RETURN 1"),
        Err(ErrorClass::UndefinedVariable)
    );
    assert_eq!(
        run("CALL test.proc(1) YIELD out, out AS out RETURN out"),
        Err(ErrorClass::VariableAlreadyBound)
    );
    assert_eq!(
        run("WITH 1 AS out CALL test.proc(1) YIELD out RETURN out"),
        Err(ErrorClass::VariableAlreadyBound)
    );
    assert_eq!(
        run("CALL test.proc YIELD out RETURN out"),
        Err(ErrorClass::InvalidArgumentPassingMode)
    );
    assert_eq!(
        run("CALL test.proc(1) YIELD * RETURN 1"),
        Err(ErrorClass::UnexpectedSyntax)
    );
    assert_eq!(
        run("MATCH (n) CALL test.proc(count(n)) YIELD out RETURN out"),
        Err(ErrorClass::InvalidAggregation)
    );
    assert_eq!(run("CALL test.proc(1) YIELD out RETURN out"), Ok(()));
    assert_eq!(
        run("CALL test.proc(1) YIELD out AS o WHERE o > 1 RETURN o"),
        Ok(())
    );
    assert_eq!(run("CALL test.void()"), Ok(()));
    assert_eq!(run("MATCH (n) CALL test.void() RETURN n"), Ok(()));
}
