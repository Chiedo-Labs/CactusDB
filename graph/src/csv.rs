//! Bulk CSV import and export.
//!
//! Import reads a header row and then one entity per record. A header cell is a property name,
//! optionally typed: `age:int`, `score:float`, `active:bool`, `name:string`, and `tags:string[]`
//! (an array whose items are separated by `;`). An untyped column infers its type per cell
//! (integer, float, `true`/`false`, otherwise string). An empty cell means "no such property".
//!
//! Records are committed in batches (`batch_size` rows per write transaction), so a very large
//! import neither builds one huge log record nor holds the write latch for its whole duration.
//! A failure rolls back the batch it occurred in; earlier batches stay committed, and the error
//! names the row.

use std::collections::HashMap;
use std::io::{Read, Write};

use crate::db::Database;
use crate::error::{Error, Result};
use crate::exec::val::Val;
use crate::store::{Graph, PropValue};

/// Options shared by the importers and exporters.
#[derive(Debug, Clone)]
pub struct CsvOptions {
    /// Field delimiter (default `,`).
    pub delimiter: u8,
    /// Rows per write transaction when importing (default 50,000).
    pub batch_size: usize,
}

impl Default for CsvOptions {
    fn default() -> Self {
        Self {
            delimiter: b',',
            batch_size: 50_000,
        }
    }
}

/// How to import nodes: every row becomes one node carrying `labels`.
#[derive(Debug, Clone, Default)]
pub struct NodeCsv {
    /// Labels given to each imported node.
    pub labels: Vec<String>,
    /// Parsing options.
    pub options: CsvOptions,
}

/// How to import relationships: each row connects two existing nodes found by property value.
#[derive(Debug, Clone)]
pub struct RelCsv {
    /// Relationship type.
    pub rel_type: String,
    /// Label of the start nodes.
    pub from_label: String,
    /// Property that identifies a start node.
    pub from_property: String,
    /// Column holding the start node's identifying value.
    pub from_column: String,
    /// Label of the end nodes.
    pub to_label: String,
    /// Property that identifies an end node.
    pub to_property: String,
    /// Column holding the end node's identifying value.
    pub to_column: String,
    /// Parsing options.
    pub options: CsvOptions,
}

/// What an import did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportSummary {
    /// Records read (excluding the header).
    pub rows: u64,
    /// Nodes created.
    pub nodes_created: u64,
    /// Relationships created.
    pub relationships_created: u64,
    /// Property values stored.
    pub properties_set: u64,
    /// Write transactions committed.
    pub batches: u64,
}

fn csv_err(row: u64, msg: impl std::fmt::Display) -> Error {
    Error::Io(format!("csv row {row}: {msg}"))
}

/// An RFC 4180 record reader: quoted fields may contain delimiters, quotes (`""`) and newlines.
struct Records<R: Read> {
    bytes: std::io::Bytes<std::io::BufReader<R>>,
    delim: u8,
    peeked: Option<u8>,
    line: u64,
}

impl<R: Read> Records<R> {
    fn new(r: R, delim: u8) -> Self {
        Self {
            bytes: std::io::BufReader::new(r).bytes(),
            delim,
            peeked: None,
            line: 1,
        }
    }

    fn next_byte(&mut self) -> Result<Option<u8>> {
        if let Some(b) = self.peeked.take() {
            return Ok(Some(b));
        }
        match self.bytes.next() {
            None => Ok(None),
            Some(Ok(b)) => Ok(Some(b)),
            Some(Err(e)) => Err(Error::io("read csv", &e)),
        }
    }

    /// The next record, or `None` at end of input. Blank lines are skipped.
    fn next_record(&mut self) -> Result<Option<Vec<String>>> {
        loop {
            let mut fields: Vec<Vec<u8>> = Vec::new();
            let mut cur: Vec<u8> = Vec::new();
            let mut quoted = false;
            let mut was_quoted = false;
            let mut any = false;
            loop {
                let Some(b) = self.next_byte()? else {
                    if quoted {
                        return Err(csv_err(self.line, "unterminated quoted field"));
                    }
                    if !any {
                        return Ok(None);
                    }
                    fields.push(cur);
                    break;
                };
                any = true;
                if quoted {
                    if b == b'"' {
                        match self.next_byte()? {
                            Some(b'"') => cur.push(b'"'),
                            other => {
                                quoted = false;
                                self.peeked = other;
                            }
                        }
                    } else {
                        if b == b'\n' {
                            self.line += 1;
                        }
                        cur.push(b);
                    }
                } else if b == b'"' && cur.is_empty() && !was_quoted {
                    quoted = true;
                    was_quoted = true;
                } else if b == self.delim {
                    fields.push(std::mem::take(&mut cur));
                    was_quoted = false;
                } else if b == b'\n' {
                    self.line += 1;
                    fields.push(cur);
                    break;
                } else if b == b'\r' {
                    // part of CRLF; ignore
                } else {
                    cur.push(b);
                }
            }
            if fields.len() == 1 && fields[0].is_empty() && !was_quoted {
                continue; // blank line
            }
            let mut out = Vec::with_capacity(fields.len());
            for f in fields {
                out.push(String::from_utf8(f).map_err(|_| csv_err(self.line, "invalid UTF-8"))?);
            }
            return Ok(Some(out));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Ty {
    Infer,
    Int,
    Float,
    Bool,
    Str,
}

#[derive(Debug, Clone)]
struct Column {
    name: String,
    ty: Ty,
    array: bool,
}

fn parse_header(cell: &str) -> Result<Column> {
    let (name, ty) = match cell.rsplit_once(':') {
        Some((n, t)) => (n.trim(), Some(t.trim())),
        None => (cell.trim(), None),
    };
    if name.is_empty() {
        return Err(csv_err(1, "empty column name"));
    }
    let (ty, array) = match ty {
        None => (Ty::Infer, false),
        Some(t) => {
            let (base, array) = match t.strip_suffix("[]") {
                Some(b) => (b, true),
                None => (t, false),
            };
            let ty = match base.to_ascii_lowercase().as_str() {
                "int" | "integer" | "long" => Ty::Int,
                "float" | "double" => Ty::Float,
                "bool" | "boolean" => Ty::Bool,
                "string" | "str" => Ty::Str,
                other => return Err(csv_err(1, format!("unknown column type `{other}`"))),
            };
            (ty, array)
        }
    };
    Ok(Column {
        name: name.to_string(),
        ty,
        array,
    })
}

fn parse_scalar(cell: &str, ty: Ty, row: u64, col: &str) -> Result<PropValue> {
    let bad = |what: &str| csv_err(row, format!("column `{col}`: `{cell}` is not {what}"));
    Ok(match ty {
        Ty::Str => PropValue::Str(cell.into()),
        Ty::Int => PropValue::Int(cell.trim().parse().map_err(|_| bad("an integer"))?),
        Ty::Float => PropValue::Float(cell.trim().parse().map_err(|_| bad("a number"))?),
        Ty::Bool => match cell.trim().to_ascii_lowercase().as_str() {
            "true" => PropValue::Bool(true),
            "false" => PropValue::Bool(false),
            _ => return Err(bad("true or false")),
        },
        Ty::Infer => {
            let t = cell.trim();
            if let Ok(i) = t.parse::<i64>() {
                PropValue::Int(i)
            } else if let Ok(f) = t.parse::<f64>() {
                if f.is_finite()
                    || t.eq_ignore_ascii_case("nan")
                    || t.to_ascii_lowercase().contains("inf")
                {
                    PropValue::Float(f)
                } else {
                    PropValue::Str(cell.into())
                }
            } else if t.eq_ignore_ascii_case("true") {
                PropValue::Bool(true)
            } else if t.eq_ignore_ascii_case("false") {
                PropValue::Bool(false)
            } else {
                PropValue::Str(cell.into())
            }
        }
    })
}

fn parse_cell(cell: &str, c: &Column, row: u64) -> Result<Option<PropValue>> {
    if cell.is_empty() {
        return Ok(None);
    }
    if c.array {
        let items = cell
            .split(';')
            .map(|p| parse_scalar(p, c.ty, row, &c.name))
            .collect::<Result<Vec<_>>>()?;
        // Property lists must hold one primitive type.
        return Ok(Some(PropValue::List(std::sync::Arc::new(items))));
    }
    Ok(Some(parse_scalar(cell, c.ty, row, &c.name)?))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Int(i64),
    Str(String),
}

fn key_of(v: &PropValue) -> Option<Key> {
    match v {
        PropValue::Int(i) => Some(Key::Int(*i)),
        PropValue::Str(s) => Some(Key::Str(s.to_string())),
        _ => None,
    }
}

fn read_header<R: Read>(rec: &mut Records<R>) -> Result<Vec<Column>> {
    let header = rec
        .next_record()?
        .ok_or_else(|| csv_err(1, "the file is empty (a header row is required)"))?;
    header.iter().map(|h| parse_header(h)).collect()
}

impl Database {
    /// Imports nodes from CSV (see the module docs for the format).
    pub fn import_nodes_csv(&self, input: impl Read, spec: &NodeCsv) -> Result<ImportSummary> {
        let mut rec = Records::new(input, spec.options.delimiter);
        let cols = read_header(&mut rec)?;
        let batch = spec.options.batch_size.max(1);
        let mut summary = ImportSummary::default();
        let mut pending: Vec<Vec<(String, PropValue)>> = Vec::new();
        let mut row = 1u64;
        loop {
            let next = rec.next_record()?;
            let done = next.is_none();
            if let Some(fields) = next {
                row += 1;
                if fields.len() > cols.len() {
                    return Err(csv_err(
                        row,
                        format!("{} fields but the header has {}", fields.len(), cols.len()),
                    ));
                }
                let mut props = Vec::new();
                for (c, cell) in cols.iter().zip(&fields) {
                    if let Some(v) = parse_cell(cell, c, row)? {
                        props.push((c.name.clone(), v));
                    }
                }
                pending.push(props);
            }
            if pending.len() >= batch || (done && !pending.is_empty()) {
                let rows = std::mem::take(&mut pending);
                let n = rows.len() as u64;
                let props = self.write_with(|g| {
                    let labels: Vec<u32> = spec.labels.iter().map(|l| g.intern_label(l)).collect();
                    let mut set = 0u64;
                    for props in rows {
                        let ps: Vec<(u32, PropValue)> = props
                            .into_iter()
                            .map(|(k, v)| (g.intern_prop_key(&k), v))
                            .collect();
                        set += ps.len() as u64;
                        g.create_node(&labels, ps);
                    }
                    Ok(set)
                })?;
                summary.rows += n;
                summary.nodes_created += n;
                summary.properties_set += props;
                summary.batches += 1;
            }
            if done {
                return Ok(summary);
            }
        }
    }

    /// Imports relationships from CSV: each row connects the node labelled `from_label` whose
    /// `from_property` equals the `from_column` cell to the node labelled `to_label` whose
    /// `to_property` equals the `to_column` cell. Other columns become relationship properties.
    /// Both endpoints must exist when the row is read (import nodes first).
    pub fn import_relationships_csv(
        &self,
        input: impl Read,
        spec: &RelCsv,
    ) -> Result<ImportSummary> {
        let mut rec = Records::new(input, spec.options.delimiter);
        let cols = read_header(&mut rec)?;
        let find = |name: &str| {
            cols.iter()
                .position(|c| c.name == name)
                .ok_or_else(|| csv_err(1, format!("no column named `{name}`")))
        };
        let (fi, ti) = (find(&spec.from_column)?, find(&spec.to_column)?);
        let index_of = |g: &Graph, label: &str, prop: &str| -> HashMap<Key, u64> {
            let mut m = HashMap::new();
            if let (Some(l), Some(k)) = (g.label_id(label), g.prop_key_id(prop)) {
                for id in g.label_members(l) {
                    if let Some(key) = g.node_prop(id, k).as_ref().and_then(key_of) {
                        m.entry(key).or_insert(id);
                    }
                }
            }
            m
        };
        let snap = self.snapshot_graph();
        let from_index = index_of(&snap, &spec.from_label, &spec.from_property);
        let to_index = if spec.to_label == spec.from_label && spec.to_property == spec.from_property
        {
            from_index.clone()
        } else {
            index_of(&snap, &spec.to_label, &spec.to_property)
        };
        drop(snap);
        let batch = spec.options.batch_size.max(1);
        let mut summary = ImportSummary::default();
        type Edge = (u64, u64, Vec<(String, PropValue)>);
        let mut pending: Vec<Edge> = Vec::new();
        let mut row = 1u64;
        loop {
            let next = rec.next_record()?;
            let done = next.is_none();
            if let Some(fields) = next {
                row += 1;
                if fields.len() > cols.len() {
                    return Err(csv_err(
                        row,
                        format!("{} fields but the header has {}", fields.len(), cols.len()),
                    ));
                }
                let endpoint = |i: usize, index: &HashMap<Key, u64>, what: &str| -> Result<u64> {
                    let cell = fields.get(i).map(String::as_str).unwrap_or("");
                    let v = parse_cell(cell, &cols[i], row)?.ok_or_else(|| {
                        csv_err(row, format!("column `{}` is empty", cols[i].name))
                    })?;
                    key_of(&v)
                        .and_then(|k| index.get(&k).copied())
                        .ok_or_else(|| {
                            csv_err(row, format!("no {what} node with the value `{cell}`"))
                        })
                };
                let src = endpoint(fi, &from_index, "start")?;
                let dst = endpoint(ti, &to_index, "end")?;
                let mut props = Vec::new();
                for (i, (c, cell)) in cols.iter().zip(&fields).enumerate() {
                    if i == fi || i == ti {
                        continue;
                    }
                    if let Some(v) = parse_cell(cell, c, row)? {
                        props.push((c.name.clone(), v));
                    }
                }
                pending.push((src, dst, props));
            }
            if pending.len() >= batch || (done && !pending.is_empty()) {
                let edges = std::mem::take(&mut pending);
                let n = edges.len() as u64;
                let set = self.write_with(|g| {
                    let ty = g.intern_rel_type(&spec.rel_type)?;
                    let mut set = 0u64;
                    for (s, d, props) in edges {
                        if !g.node_exists(s) || !g.node_exists(d) {
                            return Err(Error::runtime(
                                "an endpoint was deleted during the import",
                            ));
                        }
                        let ps: Vec<(u32, PropValue)> = props
                            .into_iter()
                            .map(|(k, v)| (g.intern_prop_key(&k), v))
                            .collect();
                        set += ps.len() as u64;
                        g.create_edge(ty, s, d, ps)?;
                    }
                    Ok(set)
                })?;
                summary.rows += n;
                summary.relationships_created += n;
                summary.properties_set += set;
                summary.batches += 1;
            }
            if done {
                return Ok(summary);
            }
        }
    }

    /// Exports nodes (all, or those carrying `label`) as CSV from one consistent snapshot. Columns:
    /// `_id`, `_labels` (`;`-separated), then every property key in use.
    pub fn export_nodes_csv(
        &self,
        label: Option<&str>,
        out: impl Write,
        delimiter: u8,
    ) -> Result<u64> {
        let g = self.snapshot_graph();
        let ids: Vec<u64> = match label {
            Some(l) => match g.label_id(l) {
                Some(l) => g.label_members(l).collect(),
                None => Vec::new(),
            },
            None => g.live_nodes().collect(),
        };
        let mut keys: Vec<u32> = Vec::new();
        for &id in &ids {
            for (k, _) in g.node_props(id) {
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        }
        keys.sort_by(|a, b| g.prop_key_name(*a).cmp(g.prop_key_name(*b)));
        let mut w = CsvWriter::new(out, delimiter);
        let mut header = vec!["_id".to_string(), "_labels".to_string()];
        header.extend(keys.iter().map(|k| g.prop_key_name(*k).to_string()));
        w.record(&header)?;
        for &id in &ids {
            let labels: Vec<&str> = g.node_labels(id).iter().map(|l| g.label_name(*l)).collect();
            let mut rec = vec![id.to_string(), labels.join(";")];
            for &k in &keys {
                rec.push(
                    g.node_prop(id, k)
                        .map_or(String::new(), |v| cell_text(&g, v)),
                );
            }
            w.record(&rec)?;
        }
        w.finish()?;
        Ok(ids.len() as u64)
    }

    /// Exports relationships (all, or of one type) as CSV: `_id`, `_type`, `_start`, `_end`, then
    /// every property key in use. `_start` and `_end` are node ids.
    pub fn export_relationships_csv(
        &self,
        rel_type: Option<&str>,
        out: impl Write,
        delimiter: u8,
    ) -> Result<u64> {
        let g = self.snapshot_graph();
        let types: Vec<u32> = match rel_type {
            Some(t) => g.rel_type_id(t).into_iter().collect(),
            None => (0..g.rel_type_count() as u32).collect(),
        };
        let rels: Vec<_> = types.iter().flat_map(|&t| g.rels_of_type(t)).collect();
        let mut keys: Vec<u32> = Vec::new();
        for &r in &rels {
            for (k, _) in g.rel_props(r) {
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        }
        keys.sort_by(|a, b| g.prop_key_name(*a).cmp(g.prop_key_name(*b)));
        let mut w = CsvWriter::new(out, delimiter);
        let mut header: Vec<String> = ["_id", "_type", "_start", "_end"]
            .map(String::from)
            .to_vec();
        header.extend(keys.iter().map(|k| g.prop_key_name(*k).to_string()));
        w.record(&header)?;
        for &r in &rels {
            let (s, d) = g.rel_endpoints(r);
            let mut rec = vec![
                r.external_id().to_string(),
                g.rel_type_name(r.ty).to_string(),
                s.to_string(),
                d.to_string(),
            ];
            for &k in &keys {
                rec.push(g.rel_prop(r, k).map_or(String::new(), |v| cell_text(&g, v)));
            }
            w.record(&rec)?;
        }
        w.finish()?;
        Ok(rels.len() as u64)
    }
}

fn cell_text(g: &Graph, v: PropValue) -> String {
    use crate::value::Value;
    match Val::from_prop(v).materialize(g) {
        Value::String(s) => s,
        Value::List(items) => items
            .into_iter()
            .map(|i| match i {
                Value::String(s) => s,
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join(";"),
        other => other.to_string(),
    }
}

struct CsvWriter<W: Write> {
    out: std::io::BufWriter<W>,
    delim: u8,
}

impl<W: Write> CsvWriter<W> {
    fn new(out: W, delim: u8) -> Self {
        Self {
            out: std::io::BufWriter::new(out),
            delim,
        }
    }

    fn record(&mut self, fields: &[String]) -> Result<()> {
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                self.out
                    .write_all(&[self.delim])
                    .map_err(|e| Error::io("write csv", &e))?;
            }
            let needs = f
                .bytes()
                .any(|b| b == self.delim || b == b'"' || b == b'\n' || b == b'\r');
            let text = if needs {
                format!("\"{}\"", f.replace('"', "\"\""))
            } else {
                f.clone()
            };
            self.out
                .write_all(text.as_bytes())
                .map_err(|e| Error::io("write csv", &e))?;
        }
        self.out
            .write_all(b"\n")
            .map_err(|e| Error::io("write csv", &e))
    }

    fn finish(mut self) -> Result<()> {
        self.out.flush().map_err(|e| Error::io("write csv", &e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records(s: &str) -> Vec<Vec<String>> {
        let mut r = Records::new(s.as_bytes(), b',');
        let mut out = Vec::new();
        while let Some(x) = r.next_record().unwrap() {
            out.push(x);
        }
        out
    }

    #[test]
    fn parser_handles_quotes_newlines_crlf_and_blank_lines() {
        let got = records("a,b\r\n\"x,1\",\"he said \"\"hi\"\"\"\n\n\"multi\nline\",\n,last");
        assert_eq!(
            got,
            vec![
                vec!["a", "b"],
                vec!["x,1", "he said \"hi\""],
                vec!["multi\nline", ""],
                vec!["", "last"],
            ]
        );
        assert!(
            Records::new("\"open".as_bytes(), b',')
                .next_record()
                .is_err()
        );
        assert_eq!(records("a;b\n1;2").len(), 2);
    }

    #[test]
    fn headers_and_cells_are_typed() {
        let c = parse_header("age:int").unwrap();
        assert_eq!((c.name.as_str(), c.ty, c.array), ("age", Ty::Int, false));
        let c = parse_header("tags:string[]").unwrap();
        assert_eq!((c.ty, c.array), (Ty::Str, true));
        assert!(parse_header("x:wat").is_err());
        assert_eq!(
            parse_scalar("12", Ty::Infer, 2, "c").unwrap(),
            PropValue::Int(12)
        );
        assert_eq!(
            parse_scalar("1.5", Ty::Infer, 2, "c").unwrap(),
            PropValue::Float(1.5)
        );
        assert_eq!(
            parse_scalar("TRUE", Ty::Infer, 2, "c").unwrap(),
            PropValue::Bool(true)
        );
        assert_eq!(
            parse_scalar("007", Ty::Str, 2, "c").unwrap(),
            PropValue::Str("007".into())
        );
        assert!(
            parse_scalar("x", Ty::Int, 5, "age")
                .unwrap_err()
                .to_string()
                .contains("row 5")
        );
    }
}
