//! The interactive shell: reads statements (ended by `;`) and shows results as tables. It runs
//! against an embedded database (`--data-dir` or in memory) or a remote server over Bolt.

use std::io::{BufRead, Write};

use cactusdb_graph::{Database, Value, WriteTransaction};

use cactusdb_server::client::BoltClient;
use cactusdb_server::convert::write_value;
use cactusdb_server::packstream::{Pack, Writer, decode};

/// A rendered result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    /// Column names.
    pub columns: Vec<String>,
    /// Rows of rendered cells.
    pub rows: Vec<Vec<String>>,
    /// A one-line summary (counters), possibly empty.
    pub summary: String,
}

/// Where statements run.
pub trait Backend {
    /// Runs a statement.
    fn run(&mut self, query: &str) -> Result<Table, String>;
    /// Starts an explicit transaction.
    fn begin(&mut self) -> Result<(), String>;
    /// Commits the explicit transaction.
    fn commit(&mut self) -> Result<(), String>;
    /// Rolls the explicit transaction back.
    fn rollback(&mut self) -> Result<(), String>;
    /// Switches to another graph (`:use name`). Backends with a single graph refuse.
    fn use_graph(&mut self, _name: &str) -> Result<(), String> {
        Err("this shell has a single graph".into())
    }
}

/// Renders a PackStream value the way the shell shows cells.
pub fn render_pack(p: &Pack) -> String {
    fn props(m: &[(String, Pack)]) -> String {
        if m.is_empty() {
            return String::new();
        }
        let items: Vec<String> = m
            .iter()
            .map(|(k, v)| format!("{k}: {}", render_pack(v)))
            .collect();
        format!(" {{{}}}", items.join(", "))
    }
    match p {
        Pack::Null => "null".into(),
        Pack::Bool(b) => b.to_string(),
        Pack::Int(i) => i.to_string(),
        Pack::Float(f) => {
            if f.fract() == 0.0 && f.is_finite() && f.abs() < 1e15 {
                format!("{f:.1}")
            } else {
                f.to_string()
            }
        }
        Pack::String(s) => format!("{s:?}"),
        Pack::Bytes(b) => format!("<{} bytes>", b.len()),
        Pack::List(l) => format!(
            "[{}]",
            l.iter().map(render_pack).collect::<Vec<_>>().join(", ")
        ),
        Pack::Map(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, v)| format!("{k}: {}", render_pack(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Pack::Struct(s) => match (s.tag, s.fields.as_slice()) {
            (0x4E, [_, Pack::List(labels), Pack::Map(m), ..]) => {
                let l: String = labels
                    .iter()
                    .filter_map(Pack::as_str)
                    .map(|l| format!(":{l}"))
                    .collect();
                format!("({l}{})", props(m))
            }
            (0x52, [_, _, _, Pack::String(t), Pack::Map(m), ..]) => format!("[:{t}{}]", props(m)),
            (0x50, [Pack::List(n), Pack::List(r), ..]) => {
                format!("<path of {} nodes, {} relationships>", n.len(), r.len())
            }
            (0x44, [Pack::Int(d)]) => format!("date(days={d})"),
            (tag, f) => format!(
                "struct 0x{tag:02X}({})",
                f.iter().map(render_pack).collect::<Vec<_>>().join(", ")
            ),
        },
    }
}

fn render_value(v: &Value) -> String {
    let mut buf = Vec::new();
    match write_value(&mut Writer::new(&mut buf), v) {
        Ok(()) => decode(&buf).map_or_else(|e| e.to_string(), |p| render_pack(&p)),
        Err(e) => format!("<{e}>"),
    }
}

/// Draws a table with `+---+` borders.
pub fn draw(t: &Table) -> String {
    let mut w: Vec<usize> = t.columns.iter().map(|c| c.chars().count()).collect();
    for r in &t.rows {
        for (i, c) in r.iter().enumerate() {
            if i < w.len() {
                w[i] = w[i].max(c.chars().count());
            }
        }
    }
    let line = |cells: &[String]| {
        let mut s = String::from("|");
        for (i, c) in cells.iter().enumerate() {
            s.push_str(&format!(
                " {c:<width$} |",
                width = w.get(i).copied().unwrap_or(0)
            ));
        }
        s
    };
    let rule = format!(
        "+{}+",
        w.iter()
            .map(|n| "-".repeat(n + 2))
            .collect::<Vec<_>>()
            .join("+")
    );
    let mut out = String::new();
    if !t.columns.is_empty() {
        out += &format!("{rule}\n{}\n{rule}\n", line(&t.columns));
        for r in &t.rows {
            out += &format!("{}\n", line(r));
        }
        out += &format!("{rule}\n");
    }
    out += &format!(
        "{} row{}",
        t.rows.len(),
        if t.rows.len() == 1 { "" } else { "s" }
    );
    if !t.summary.is_empty() {
        out += &format!(" ({})", t.summary);
    }
    out.push('\n');
    out
}

/// An embedded database backend.
#[derive(Debug)]
pub struct Embedded {
    db: Database,
    tx: Option<WriteTransaction>,
    graphs: Option<cactusdb_graph::Graphs>,
}

impl Embedded {
    /// Wraps a database.
    pub fn new(db: Database) -> Self {
        Self {
            db,
            tx: None,
            graphs: None,
        }
    }

    /// Wraps a registry and one of its graphs; `:use name` switches (creating the graph).
    pub fn with_graphs(graphs: cactusdb_graph::Graphs, db: Database) -> Self {
        Self {
            db,
            tx: None,
            graphs: Some(graphs),
        }
    }
}

impl Backend for Embedded {
    fn use_graph(&mut self, name: &str) -> Result<(), String> {
        if self.tx.is_some() {
            return Err("cannot switch graphs inside a transaction".into());
        }
        let graphs = self
            .graphs
            .as_ref()
            .ok_or("this shell has a single graph")?;
        self.db = graphs.get_or_create(name).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn run(&mut self, q: &str) -> Result<Table, String> {
        let r = match &mut self.tx {
            Some(t) => t.execute(q),
            None => self.db.execute(q),
        }
        .map_err(|e| e.to_string())?;
        let st = r.stats();
        let mut parts = Vec::new();
        for (n, l) in [
            (st.nodes_created, "nodes created"),
            (st.relationships_created, "relationships created"),
            (st.properties_set, "properties set"),
            (st.labels_added, "labels added"),
            (st.nodes_deleted, "nodes deleted"),
            (st.relationships_deleted, "relationships deleted"),
        ] {
            if n > 0 {
                parts.push(format!("{n} {l}"));
            }
        }
        Ok(Table {
            columns: r.columns().to_vec(),
            rows: r
                .rows()
                .iter()
                .map(|row| row.iter().map(render_value).collect())
                .collect(),
            summary: parts.join(", "),
        })
    }
    fn begin(&mut self) -> Result<(), String> {
        if self.tx.is_some() {
            return Err("a transaction is already open".into());
        }
        self.tx = Some(self.db.begin_write().map_err(|e| e.to_string())?);
        Ok(())
    }
    fn commit(&mut self) -> Result<(), String> {
        self.tx
            .take()
            .ok_or("no transaction is open")?
            .commit()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    fn rollback(&mut self) -> Result<(), String> {
        self.tx.take().ok_or("no transaction is open")?.rollback();
        Ok(())
    }
}

/// A remote server backend (over Bolt).
#[derive(Debug)]
pub struct Remote {
    client: BoltClient,
    in_tx: bool,
}

impl Remote {
    /// Wraps a connected client.
    pub fn new(client: BoltClient) -> Self {
        Self {
            client,
            in_tx: false,
        }
    }
}

impl Backend for Remote {
    fn use_graph(&mut self, name: &str) -> Result<(), String> {
        if self.in_tx {
            return Err("cannot switch graphs inside a transaction".into());
        }
        // the graph is checked on the first statement; make that happen now
        self.client.select_graph(name);
        self.client
            .run("RETURN 1", vec![])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn run(&mut self, q: &str) -> Result<Table, String> {
        let r = self.client.run(q, vec![]).map_err(|e| e.to_string())?;
        let summary = r
            .summary
            .get("stats")
            .and_then(Pack::as_map)
            .map_or_else(String::new, |m| {
                m.iter()
                    .filter(|(k, _)| k != "contains-updates")
                    .map(|(k, v)| format!("{} {}", render_pack(v), k.replace('-', " ")))
                    .collect::<Vec<_>>()
                    .join(", ")
            });
        Ok(Table {
            columns: r.fields,
            rows: r
                .records
                .iter()
                .map(|row| row.iter().map(render_pack).collect())
                .collect(),
            summary,
        })
    }
    fn begin(&mut self) -> Result<(), String> {
        self.client.begin("w").map_err(|e| e.to_string())?;
        self.in_tx = true;
        Ok(())
    }
    fn commit(&mut self) -> Result<(), String> {
        self.in_tx = false;
        self.client.commit().map(|_| ()).map_err(|e| e.to_string())
    }
    fn rollback(&mut self) -> Result<(), String> {
        self.in_tx = false;
        self.client.rollback().map_err(|e| e.to_string())
    }
}

const HELP: &str = "End a statement with `;`.  Commands: :begin  :commit  :rollback  :use <graph>  :help  :quit\n\
     Graphs: CREATE GRAPH <name>;  DROP GRAPH <name>;  SHOW GRAPHS;\n";

/// Runs the shell until end of input or `:quit`. With `prompt` set it prints prompts (use it when the
/// input is a terminal). Returns the number of statements that failed.
pub fn run<B: Backend, R: BufRead, W: Write>(
    b: &mut B,
    input: R,
    out: &mut W,
    prompt: bool,
) -> std::io::Result<usize> {
    let (mut buf, mut failed) = (String::new(), 0usize);
    let show = |out: &mut W, p: &str| -> std::io::Result<()> {
        if prompt {
            write!(out, "{p}")?;
            out.flush()?;
        }
        Ok(())
    };
    show(out, "cactusdb> ")?;
    for line in input.lines() {
        let line = line?;
        let t = line.trim();
        if buf.is_empty() && t.starts_with(':') {
            let r = match t {
                ":quit" | ":exit" => break,
                ":help" => {
                    out.write_all(HELP.as_bytes())?;
                    Ok(())
                }
                ":begin" => b.begin(),
                ":commit" => b.commit(),
                ":rollback" => b.rollback(),
                other if other.starts_with(":use ") => b.use_graph(other[5..].trim()),
                other => Err(format!("unknown command {other} (try :help)")),
            };
            if let Err(e) = r {
                failed += 1;
                writeln!(out, "error: {e}")?;
            }
            show(out, "cactusdb> ")?;
            continue;
        }
        if t.is_empty() && buf.is_empty() {
            show(out, "cactusdb> ")?;
            continue;
        }
        buf.push_str(&line);
        buf.push('\n');
        if buf.trim_end().ends_with(';') {
            let q = buf.trim_end().trim_end_matches(';').to_string();
            buf.clear();
            match b.run(&q) {
                Ok(t) => out.write_all(draw(&t).as_bytes())?,
                Err(e) => {
                    failed += 1;
                    writeln!(out, "error: {e}")?;
                }
            }
            show(out, "cactusdb> ")?;
        } else {
            show(out, "     ...> ")?;
        }
    }
    Ok(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(input: &str) -> (String, usize) {
        let mut b = Embedded::new(Database::open_in_memory().unwrap());
        let mut out = Vec::new();
        let failed = run(&mut b, input.as_bytes(), &mut out, false).unwrap();
        (String::from_utf8(out).unwrap(), failed)
    }

    #[test]
    fn statements_span_lines_and_results_are_tables() {
        let (out, failed) = session(
            "CREATE (:P {name: 'a'}),\n  (:P {name: 'b'});\nMATCH (n:P) RETURN n.name AS name ORDER BY name;\n",
        );
        assert_eq!(failed, 0);
        assert!(out.contains("2 nodes created"), "{out}");
        assert!(out.contains("| \"a\""), "{out}");
        assert!(out.contains("2 rows"), "{out}");
    }

    #[test]
    fn errors_are_reported_and_counted_and_transactions_work() {
        let (out, failed) = session(
            "RETRUN 1;\n:begin\nCREATE (:T);\n:rollback\nMATCH (n:T) RETURN count(n) AS c;\n:commit\n:nope\n",
        );
        assert_eq!(failed, 3, "{out}");
        assert!(out.contains("error:"));
        assert!(out.contains("| 0 "), "rolled back: {out}");
        assert!(out.contains("no transaction is open"));
    }

    #[test]
    fn cells_render_like_cypher() {
        let (out, _) = session(
            "CREATE (:A {x: 1})-[:R {w: 2.5}]->(:B);\nMATCH (a)-[r]->(b) RETURN a, r, [1, 'x', null] AS l, {k: true} AS m;\n",
        );
        assert!(out.contains("(:A {x: 1})"), "{out}");
        assert!(out.contains("[:R {w: 2.5}]"), "{out}");
        assert!(out.contains("[1, \"x\", null]"), "{out}");
        assert!(out.contains("{k: true}"), "{out}");
    }
}
