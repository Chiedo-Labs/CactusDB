//! CSV bulk import and export.

use cactusdb_graph::{CsvOptions, Database, NodeCsv, RelCsv};

fn people_csv() -> &'static str {
    "id:int,name:string,age:int,score:float,active:bool,tags:string[],bio\n\
     1,Ann,30,1.5,true,a;b,\"Likes \"\"graphs\"\", and\nnewlines\"\n\
     2,Bob,,2.0,false,,plain\n\
     3,\"Cy, Jr.\",41,,,x,\n"
}

fn rel_spec(batch: usize) -> RelCsv {
    RelCsv {
        rel_type: "KNOWS".into(),
        from_label: "Person".into(),
        from_property: "id".into(),
        from_column: "from".into(),
        to_label: "Person".into(),
        to_property: "id".into(),
        to_column: "to".into(),
        options: CsvOptions {
            batch_size: batch,
            ..CsvOptions::default()
        },
    }
}

#[test]
fn imports_typed_nodes_and_relationships() {
    let db = Database::open_in_memory().unwrap();
    let s = db
        .import_nodes_csv(
            people_csv().as_bytes(),
            &NodeCsv {
                labels: vec!["Person".into()],
                options: CsvOptions {
                    batch_size: 2,
                    ..CsvOptions::default()
                },
            },
        )
        .unwrap();
    assert_eq!((s.rows, s.nodes_created, s.batches), (3, 3, 2));
    let r = db
        .execute(
            "MATCH (p:Person) RETURN p.name, p.age, p.score, p.active, p.tags, p.bio ORDER BY p.id",
        )
        .unwrap();
    assert_eq!(format!("{}", r.rows()[0][4]), "['a', 'b']");
    assert_eq!(
        r.rows()[0][5].as_str(),
        Some("Likes \"graphs\", and\nnewlines")
    );
    assert!(
        matches!(r.rows()[1][1], cactusdb_graph::Value::Null),
        "empty cell = no property"
    );
    assert_eq!(r.rows()[2][0].as_str(), Some("Cy, Jr."));

    let rels = "from,to,since:int,note\n1,2,2010,met\n2,3,2012,\n1,3,,\n";
    let s = db
        .import_relationships_csv(rels.as_bytes(), &rel_spec(2))
        .unwrap();
    assert_eq!((s.rows, s.relationships_created, s.batches), (3, 3, 2));
    let r = db
        .execute(
            "MATCH (a:Person {id: 1})-[r:KNOWS]->(b) RETURN b.id, r.since, r.note ORDER BY b.id",
        )
        .unwrap();
    assert_eq!(r.len(), 2);
    assert_eq!(r.rows()[0][2].as_str(), Some("met"));
}

#[test]
fn errors_name_the_row_and_keep_earlier_batches() {
    let db = Database::open_in_memory().unwrap();
    let csv = "n:int\n1\n2\n3\nfour\n5\n";
    let spec = NodeCsv {
        labels: vec!["N".into()],
        options: CsvOptions {
            batch_size: 2,
            ..CsvOptions::default()
        },
    };
    let err = db.import_nodes_csv(csv.as_bytes(), &spec).unwrap_err();
    assert!(err.to_string().contains("row 5"), "{err}");
    // Parsing runs ahead of committing, so the first batches were committed before the bad row
    // was reached (rows 1 and 2, then 3 is pending when row 5 fails).
    assert_eq!(db.node_count(), 2);
    assert!(db.import_nodes_csv("".as_bytes(), &spec).is_err());
    assert!(
        db.import_nodes_csv("a,b\n1,2,3\n".as_bytes(), &spec)
            .is_err(),
        "too many fields"
    );
    let err = db
        .import_relationships_csv("from,to\n1,99\n".as_bytes(), &rel_spec(10))
        .unwrap_err();
    assert!(err.to_string().contains("row 2"), "{err}");
}

#[test]
fn export_and_reimport_round_trip() {
    let a = Database::open_in_memory().unwrap();
    a.import_nodes_csv(
        people_csv().as_bytes(),
        &NodeCsv {
            labels: vec!["Person".into()],
            ..NodeCsv::default()
        },
    )
    .unwrap();
    a.execute(
        "MATCH (p:Person {id: 1}), (q:Person {id: 3}) CREATE (p)-[:KNOWS {since: 1999}]->(q)",
    )
    .unwrap();
    let mut nodes = Vec::new();
    assert_eq!(
        a.export_nodes_csv(Some("Person"), &mut nodes, b',')
            .unwrap(),
        3
    );
    let mut rels = Vec::new();
    assert_eq!(
        a.export_relationships_csv(None, &mut rels, b',').unwrap(),
        1
    );
    let text = String::from_utf8(nodes.clone()).unwrap();
    assert!(
        text.starts_with("_id,_labels,active,age,bio,id,name,score,tags\n"),
        "{text}"
    );
    assert!(
        text.contains("\"Likes \"\"graphs\"\", and\nnewlines\""),
        "{text}"
    );

    // Re-import (typed headers are not emitted, so types are inferred) into a fresh database.
    let b = Database::open_in_memory().unwrap();
    let csv = String::from_utf8(nodes)
        .unwrap()
        .replacen("_id,_labels,", "x,y,", 1);
    b.import_nodes_csv(csv.as_bytes(), &NodeCsv::default())
        .unwrap();
    assert_eq!(b.node_count(), 3);
    let r = b
        .execute("MATCH (n) WHERE n.name = 'Ann' RETURN n.age, n.bio")
        .unwrap();
    assert_eq!(r.rows()[0][0].as_i64(), Some(30));
    assert_eq!(
        r.rows()[0][1].as_str(),
        Some("Likes \"graphs\", and\nnewlines")
    );
    let rel_text = String::from_utf8(rels).unwrap();
    assert!(
        rel_text.starts_with("_id,_type,_start,_end,since\n"),
        "{rel_text}"
    );
    assert!(rel_text.contains(",KNOWS,0,2,1999"), "{rel_text}");
    let mut empty = Vec::new();
    assert_eq!(
        a.export_nodes_csv(Some("Nope"), &mut empty, b',').unwrap(),
        0
    );
}

#[test]
fn imports_are_durable() {
    let dir = std::env::temp_dir().join(format!("cactusdb-m4-csv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    {
        let db = Database::open(&dir).unwrap();
        let mut csv = String::from("id:int,name\n");
        for i in 0..500 {
            csv += &format!("{i},n{i}\n");
        }
        let spec = NodeCsv {
            labels: vec!["Person".into()],
            options: CsvOptions {
                batch_size: 100,
                ..CsvOptions::default()
            },
        };
        assert_eq!(
            db.import_nodes_csv(csv.as_bytes(), &spec).unwrap().batches,
            5
        );
        let rels: String = std::iter::once("from,to\n".to_string())
            .chain((0..499).map(|i| format!("{i},{}\n", i + 1)))
            .collect();
        db.import_relationships_csv(rels.as_bytes(), &rel_spec(200))
            .unwrap();
        assert_eq!(db.stats().lsn, 5 + 3);
    }
    let db = Database::open(&dir).unwrap();
    assert_eq!((db.node_count(), db.relationship_count()), (500, 499));
    let r = db
        .execute("MATCH (a:Person {id: 0})-[:KNOWS*100]->(b) RETURN b.id")
        .unwrap();
    assert_eq!(r.rows()[0][0].as_i64(), Some(100));
    let _ = std::fs::remove_dir_all(&dir);
}
