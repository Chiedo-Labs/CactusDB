//! Error quality: classes, locations, rendered carets and suggestions.

use cactusdb_cypher::*;

fn err(src: &str) -> ParseError {
    match parse(src) {
        Err(e) => e,
        Ok(q) => analyze(&q, &AnalyzeOptions::default()).expect_err(src),
    }
}

#[test]
fn rendered_message_points_at_the_problem() {
    let src = "MATCH (a:Person\nWHERE a.age > 3\nRETURN a";
    let e = err(src);
    assert_eq!(e.class, ErrorClass::UnexpectedSyntax);
    assert_eq!(e.line_col(src), (2, 1));
    let r = e.render(src);
    assert!(r.contains("line 2, column 1"), "{r}");
    assert!(r.contains("WHERE a.age > 3\n  ^^^^^"), "{r}");
    assert!(r.contains("expected `)`"), "{r}");
}

#[test]
fn keyword_typos_get_suggestions() {
    for (src, want) in [
        ("MATCH (n) RETRUN n", "RETURN"),
        ("MATCH (n) WHRE n.x = 1 RETURN n", "WHERE"),
        ("MATCH (n) RETURN n LIMT 1", "LIMIT"),
        ("MATCH (n) WITH n ODER BY n.x RETURN n", "ORDER"),
    ] {
        let e = err(src);
        assert!(
            e.help.iter().any(|h| h.contains(want)),
            "{src}: {:?} / {}",
            e.help,
            e.message
        );
    }
}

#[test]
fn common_mistakes_have_targeted_help() {
    let e = err("MATCH (n) WHERE n.a == 1 RETURN n");
    assert!(e.help.iter().any(|h| h.contains("`=`")), "{e:?}");
    let e = err("MATCH (n) WHERE n.a != 1 RETURN n");
    assert!(e.help.iter().any(|h| h.contains("<>")), "{e:?}");
    let e = err("MATCH (n) WHERE n.a = 1 && n.b = 2 RETURN n");
    assert!(e.help.iter().any(|h| h.contains("AND")), "{e:?}");
    let e = err("MATCH (n) RETURN n; MATCH (m) RETURN m");
    assert!(e.help.iter().any(|h| h.contains(';')), "{e:?}");
    let e = err("MATCH (n) RETURN n AS end");
    assert!(e.help.iter().any(|h| h.contains("backquote")), "{e:?}");
    let e = err("RETURN 'abc");
    assert!(e.help.iter().any(|h| h.contains("quote")), "{e:?}");
}

#[test]
fn semantic_errors_name_variables_and_suggest() {
    let src = "MATCH (person)-[:KNOWS]->(friend) RETURN frend.name";
    let e = err(src);
    assert_eq!(e.class, ErrorClass::UndefinedVariable);
    assert_eq!(e.kind, ErrorKind::Semantic);
    assert!(e.message.contains("frend"));
    assert!(e.help.iter().any(|h| h.contains("friend")), "{:?}", e.help);
    assert_eq!(e.span.slice(src), "frend");
}

#[test]
fn error_classes_are_stable_tck_names() {
    for (src, name) in [
        ("RETURN 9223372036854775808", "IntegerOverflow"),
        ("RETURN 1.5e999", "FloatingPointOverflow"),
        ("RETURN 0x", "InvalidNumberLiteral"),
        ("RETURN 12ab", "InvalidNumberLiteral"),
        ("RETURN '\\uZZZZ'", "InvalidUnicodeLiteral"),
        ("RETURN 1 \u{2014} 2", "InvalidUnicodeCharacter"),
        ("RETURN #", "UnexpectedSyntax"),
        ("MATCH ()-[:T..]->() RETURN 1", "InvalidRelationshipPattern"),
        (
            "MATCH ()-[:T*-2]->() RETURN 1",
            "InvalidRelationshipPattern",
        ),
        ("RETURN missing", "UndefinedVariable"),
    ] {
        let e = err(src);
        assert_eq!(e.class.tck_name(), name, "{src}: {e}");
    }
    assert_eq!(
        ErrorClass::MissingParameter.tck_category(),
        "ParameterMissing"
    );
}

#[test]
fn not_yet_supported_is_distinguished() {
    for src in [
        "FOREACH (x IN [1] | CREATE (:A))",
        "LOAD CSV FROM 'f' AS r RETURN r",
    ] {
        assert_eq!(err(src).kind, ErrorKind::Unsupported, "{src}");
    }
}

#[test]
fn render_is_total() {
    // Rendering must work for any span, including empty input and multi-byte text.
    for src in ["", "\u{1F600}", "RETURN '\u{e9}' +", "\n\n"] {
        if let Err(e) = parse(src) {
            let _ = e.render(src);
            let _ = e.line_col(src);
        }
    }
}
