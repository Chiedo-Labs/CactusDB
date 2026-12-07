//! Execution of the schema commands: `CREATE`/`DROP INDEX`/`CONSTRAINT`, `SHOW INDEXES` and
//! `SHOW CONSTRAINTS`.

use cactusdb_cypher::{
    ConstraintKind as AstConstraint, IndexKind as AstIndex, SchemaCommand, SchemaTarget,
};

use crate::error::{Error, Result};
use crate::exec::ops::QueryStats;
use crate::store::Graph;
use crate::store::index::{ConstraintDef, ConstraintKind, IndexDef, IndexKind};
use crate::value::Value;

fn node_label(t: &SchemaTarget) -> Result<&str> {
    match t {
        SchemaTarget::Node(l) => Ok(l),
        SchemaTarget::Relationship(_) => Err(Error::Unsupported(
            "indexes and constraints on relationship properties (node properties only for now)",
        )),
        _ => Err(Error::Unsupported("this schema target")),
    }
}

fn ignorable(e: &Error, classes: &[&str]) -> bool {
    e.class().is_some_and(|c| classes.contains(&c))
}

/// Applies a changing command to the working graph.
pub(crate) fn run(g: &mut Graph, cmd: &SchemaCommand) -> Result<QueryStats> {
    let mut stats = QueryStats::default();
    match cmd {
        SchemaCommand::CreateIndex {
            name,
            kind,
            target,
            properties,
            if_not_exists,
            ..
        } => {
            let label_name = node_label(target)?;
            let kind = match kind {
                AstIndex::Range => IndexKind::Range,
                AstIndex::Hash => IndexKind::Hash,
                _ => return Err(Error::Unsupported("this index kind")),
            };
            let label = g.intern_label(label_name);
            let props: Vec<u32> = properties.iter().map(|p| g.intern_prop_key(p)).collect();
            let name = name.clone().unwrap_or_else(|| {
                format!(
                    "{}_{}_{}",
                    label_name,
                    properties.join("_"),
                    kind.name().to_ascii_lowercase()
                )
            });
            let def = IndexDef {
                name,
                kind,
                label,
                props,
                owner: None,
            };
            match g.create_index(def) {
                Ok(()) => stats.indexes_added += 1,
                Err(e)
                    if *if_not_exists
                        && ignorable(
                            &e,
                            &["IndexAlreadyExists", "EquivalentSchemaRuleAlreadyExists"],
                        ) => {}
                Err(e) => return Err(e),
            }
        }
        SchemaCommand::CreateConstraint {
            name,
            kind,
            target,
            properties,
            if_not_exists,
            ..
        } => {
            let label_name = node_label(target)?;
            let kind = match kind {
                AstConstraint::Unique => ConstraintKind::Unique,
                AstConstraint::NotNull => ConstraintKind::NotNull,
                _ => return Err(Error::Unsupported("this constraint kind")),
            };
            let label = g.intern_label(label_name);
            let props: Vec<u32> = properties.iter().map(|p| g.intern_prop_key(p)).collect();
            let name = name.clone().unwrap_or_else(|| {
                format!(
                    "{}_{}_{}",
                    label_name,
                    properties.join("_"),
                    match kind {
                        ConstraintKind::Unique => "unique",
                        ConstraintKind::NotNull => "notnull",
                    }
                )
            });
            let def = ConstraintDef {
                name,
                kind,
                label,
                props,
            };
            match g.create_constraint(def) {
                Ok(()) => stats.constraints_added += 1,
                Err(e)
                    if *if_not_exists
                        && ignorable(
                            &e,
                            &[
                                "ConstraintAlreadyExists",
                                "EquivalentSchemaRuleAlreadyExists",
                            ],
                        ) => {}
                Err(e) => return Err(e),
            }
        }
        SchemaCommand::DropIndex { name, if_exists } => match g.drop_index(name) {
            Ok(()) => stats.indexes_removed += 1,
            Err(e) if *if_exists && ignorable(&e, &["IndexNotFound"]) => {}
            Err(e) => return Err(e),
        },
        SchemaCommand::DropConstraint { name, if_exists } => match g.drop_constraint(name) {
            Ok(()) => stats.constraints_removed += 1,
            Err(e) if *if_exists && ignorable(&e, &["ConstraintNotFound"]) => {}
            Err(e) => return Err(e),
        },
        _ => return Err(Error::Unsupported("this schema command")),
    }
    Ok(stats)
}

/// `true` for the commands that only read the schema.
pub(crate) fn is_show(cmd: &SchemaCommand) -> bool {
    matches!(
        cmd,
        SchemaCommand::ShowIndexes | SchemaCommand::ShowConstraints
    )
}

fn names(g: &Graph, ids: &[u32]) -> Value {
    Value::List(
        ids.iter()
            .map(|&p| Value::String(g.prop_key_name(p).to_string()))
            .collect(),
    )
}

/// The rows of `SHOW INDEXES` / `SHOW CONSTRAINTS`: `(columns, rows)`.
pub(crate) fn show(g: &Graph, cmd: &SchemaCommand) -> (Vec<String>, Vec<Vec<Value>>) {
    let s = |x: &str| Value::String(x.to_string());
    match cmd {
        SchemaCommand::ShowIndexes => {
            let cols = [
                "name",
                "type",
                "entityType",
                "labelsOrTypes",
                "properties",
                "owningConstraint",
                "entries",
            ];
            let rows = g
                .indexes()
                .iter()
                .map(|e| {
                    vec![
                        s(&e.def.name),
                        s(e.def.kind.name()),
                        s("NODE"),
                        Value::List(vec![s(g.label_name(e.def.label))]),
                        names(g, &e.def.props),
                        e.def.owner.as_deref().map_or(Value::Null, s),
                        Value::Int(e.data.len() as i64),
                    ]
                })
                .collect();
            (cols.iter().map(ToString::to_string).collect(), rows)
        }
        _ => {
            let cols = ["name", "type", "entityType", "labelsOrTypes", "properties"];
            let rows = g
                .constraints()
                .iter()
                .map(|c| {
                    vec![
                        s(&c.name),
                        s(c.kind.name()),
                        s("NODE"),
                        Value::List(vec![s(g.label_name(c.label))]),
                        names(g, &c.props),
                    ]
                })
                .collect();
            (cols.iter().map(ToString::to_string).collect(), rows)
        }
    }
}
