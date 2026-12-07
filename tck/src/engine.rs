//! Runs TCK scenarios against the CactusDB engine: builds the scenario's graph, executes the
//! query with its parameters, and compares the result table, the side effects, or the expected
//! error. Scenario files are read with a small line scanner (like [`crate::frontend`]) so the few
//! files the Gherkin crate rejects are covered too.

use std::collections::BTreeMap;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use cactusdb_graph::{Database, Error, Params, QueryOptions, Value};

use crate::{Engine, Outcome, ScenarioRef};

#[derive(Debug, Clone, Default)]
struct Step {
    text: String,
    doc: Option<String>,
    table: Vec<Vec<String>>,
}

fn cells(line: &str) -> Vec<String> {
    let inner = line.trim().trim_start_matches('|').trim_end_matches('|');
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                chars.next();
                cur.push('|');
            }
            '|' => out.push(std::mem::take(&mut cur).trim().to_string()),
            _ => cur.push(c),
        }
    }
    out.push(cur.trim().to_string());
    out
}

fn step_text(line: &str) -> Option<&str> {
    let t = line.trim();
    for kw in ["Given ", "When ", "And ", "Then ", "But "] {
        if let Some(r) = t.strip_prefix(kw) {
            return Some(r.trim());
        }
    }
    None
}

fn parse_steps(lines: &[&str]) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim();
        if let Some(txt) = step_text(lines[i]) {
            steps.push(Step {
                text: txt.to_string(),
                ..Step::default()
            });
        } else if t == "\"\"\"" {
            let indent = lines[i].len() - lines[i].trim_start().len();
            let mut body = Vec::new();
            i += 1;
            while i < lines.len() && lines[i].trim() != "\"\"\"" {
                let l = lines[i];
                body.push(if l.len() >= indent {
                    &l[indent.min(l.len())..]
                } else {
                    l.trim_start()
                });
                i += 1;
            }
            if let Some(s) = steps.last_mut() {
                s.doc = Some(body.join("\n"));
            }
        } else if t.starts_with('|')
            && let Some(s) = steps.last_mut()
        {
            s.table.push(cells(t));
        }
        i += 1;
    }
    steps
}

/// One scenario with outline placeholders substituted.
#[derive(Debug, Clone)]
struct Scenario {
    id: String,
    steps: Vec<Step>,
}

fn extract(feature: &str, text: &str) -> Vec<Scenario> {
    let lines: Vec<&str> = text.lines().collect();
    let starts: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.trim_start().starts_with("Scenario"))
        .map(|(i, _)| i)
        .collect();
    let mut out = Vec::new();
    // A `Background:` block runs before every scenario of the feature.
    let background: Vec<Step> = match lines
        .iter()
        .position(|l| l.trim().starts_with("Background:"))
    {
        Some(bg) => parse_steps(&lines[bg + 1..starts.first().copied().unwrap_or(lines.len())]),
        None => Vec::new(),
    };
    for (k, &a) in starts.iter().enumerate() {
        let b = starts.get(k + 1).copied().unwrap_or(lines.len());
        let block = &lines[a..b];
        let head = block[0].trim();
        let name = head.split_once(':').map_or("", |x| x.1).trim().to_string();
        let outline = head.starts_with("Scenario Outline") || head.starts_with("Scenario Template");
        let ex = block.iter().position(|l| {
            let t = l.trim();
            t.starts_with("Examples:") || t.starts_with("Scenarios:")
        });
        let body_end = ex.unwrap_or(block.len());
        let mut steps = background.clone();
        steps.extend(parse_steps(&block[1..body_end]));
        if !outline {
            out.push(Scenario {
                id: crate::scenario_id(feature, &name, None),
                steps,
            });
            continue;
        }
        let rows: Vec<Vec<String>> = block[ex.map_or(block.len(), |e| e + 1)..]
            .iter()
            .filter(|l| l.trim().starts_with('|'))
            .map(|l| cells(l))
            .collect();
        let Some((header, data)) = rows.split_first() else {
            continue;
        };
        for (n, row) in data.iter().enumerate() {
            let sub = |s: &str| {
                let mut r = s.to_string();
                for (h, v) in header.iter().zip(row) {
                    r = r.replace(&format!("<{h}>"), v);
                }
                r
            };
            let steps = steps
                .iter()
                .map(|s| Step {
                    text: sub(&s.text),
                    doc: s.doc.as_deref().map(sub),
                    table: s
                        .table
                        .iter()
                        .map(|r| r.iter().map(|c| sub(c)).collect())
                        .collect(),
                })
                .collect();
            out.push(Scenario {
                id: crate::scenario_id(feature, &name, Some(n + 1)),
                steps,
            });
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
enum Exp {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<Exp>),
    Map(Vec<(String, Exp)>),
    Node(Vec<String>, Vec<(String, Exp)>),
    Rel(String, Vec<(String, Exp)>),
    /// Alternating nodes and relationships; `true` = the relationship points left to right.
    Path(Vec<Exp>, Vec<bool>),
    Raw(String),
}

struct P<'a> {
    s: &'a [u8],
    i: usize,
}

impl P<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }
    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn starts(&self, t: &str) -> bool {
        self.s[self.i..].starts_with(t.as_bytes())
    }
    fn ident(&mut self) -> Option<String> {
        self.ws();
        if self.peek() == Some(b'`') {
            self.i += 1;
            let st = self.i;
            while self.peek()? != b'`' {
                self.i += 1;
            }
            let r = String::from_utf8_lossy(&self.s[st..self.i]).to_string();
            self.i += 1;
            return Some(r);
        }
        let st = self.i;
        while self
            .peek()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            self.i += 1;
        }
        (self.i > st).then(|| String::from_utf8_lossy(&self.s[st..self.i]).to_string())
    }
    fn string(&mut self) -> Option<String> {
        let q = self.peek()?;
        self.i += 1;
        let mut out = String::new();
        loop {
            let c = *self.s.get(self.i)?;
            self.i += 1;
            if c == q {
                return Some(out);
            }
            if c == b'\\' {
                let e = *self.s.get(self.i)?;
                self.i += 1;
                match e {
                    b'n' => out.push('\n'),
                    b't' => out.push('\t'),
                    b'r' => out.push('\r'),
                    b'b' => out.push('\u{8}'),
                    b'f' => out.push('\u{c}'),
                    b'u' => {
                        let h = std::str::from_utf8(self.s.get(self.i..self.i + 4)?).ok()?;
                        out.push(char::from_u32(u32::from_str_radix(h, 16).ok()?)?);
                        self.i += 4;
                    }
                    other => out.push(other as char),
                }
            } else {
                // Re-decode multi-byte UTF-8.
                let st = self.i - 1;
                let len = match c {
                    0..=0x7f => 1,
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    _ => 4,
                };
                let chunk = self.s.get(st..st + len)?;
                out.push_str(std::str::from_utf8(chunk).ok()?);
                self.i = st + len;
            }
        }
    }
    fn props(&mut self) -> Option<Vec<(String, Exp)>> {
        let mut out = Vec::new();
        if !self.eat(b'{') {
            return Some(out);
        }
        if self.eat(b'}') {
            return Some(out);
        }
        loop {
            let k = self.ident()?;
            if !self.eat(b':') {
                return None;
            }
            out.push((k, self.value()?));
            if self.eat(b'}') {
                return Some(out);
            }
            if !self.eat(b',') {
                return None;
            }
        }
    }
    fn node(&mut self) -> Option<Exp> {
        if !self.eat(b'(') {
            return None;
        }
        let mut labels = Vec::new();
        while self.eat(b':') {
            labels.push(self.ident()?);
        }
        let props = self.props()?;
        self.eat(b')').then_some(Exp::Node(labels, props))
    }
    fn rel(&mut self) -> Option<Exp> {
        if !self.eat(b'[') {
            return None;
        }
        let mut ty = String::new();
        if self.eat(b':') {
            ty = self.ident()?;
        }
        let props = self.props()?;
        self.eat(b']').then_some(Exp::Rel(ty, props))
    }
    fn value(&mut self) -> Option<Exp> {
        self.ws();
        let c = self.peek()?;
        match c {
            b'\'' | b'"' => self.string().map(Exp::Str),
            b'(' => self.node(),
            b'<' => {
                self.i += 1;
                let mut elems = vec![self.node()?];
                let mut dirs = Vec::new();
                loop {
                    self.ws();
                    if self.eat(b'>') {
                        return Some(Exp::Path(elems, dirs));
                    }
                    let fwd;
                    if self.starts("<-") {
                        self.i += 2;
                        fwd = false;
                    } else if self.starts("-") {
                        self.i += 1;
                        fwd = true;
                    } else {
                        return None;
                    }
                    elems.push(self.rel()?);
                    if self.starts("->") {
                        self.i += 2;
                        if !fwd {
                            return None;
                        }
                    } else if self.starts("-") {
                        self.i += 1;
                        if fwd {
                            return None;
                        }
                    } else {
                        return None;
                    }
                    dirs.push(fwd);
                    elems.push(self.node()?);
                }
            }
            b'[' => {
                let save = self.i;
                self.i += 1;
                self.ws();
                if self.peek() == Some(b':') {
                    self.i = save;
                    return self.rel();
                }
                let mut items = Vec::new();
                if self.eat(b']') {
                    return Some(Exp::List(items));
                }
                loop {
                    items.push(self.value()?);
                    if self.eat(b']') {
                        return Some(Exp::List(items));
                    }
                    if !self.eat(b',') {
                        return None;
                    }
                }
            }
            b'{' => self.props().map(Exp::Map),
            _ => {
                let st = self.i;
                while self.peek().is_some_and(|c| {
                    !matches!(c, b',' | b']' | b'}' | b')' | b'>') && !c.is_ascii_whitespace()
                }) {
                    self.i += 1;
                }
                let w = std::str::from_utf8(&self.s[st..self.i]).ok()?;
                Some(match w {
                    "null" => Exp::Null,
                    "true" => Exp::Bool(true),
                    "false" => Exp::Bool(false),
                    "NaN" => Exp::Float(f64::NAN),
                    "Infinity" => Exp::Float(f64::INFINITY),
                    "-Infinity" => Exp::Float(f64::NEG_INFINITY),
                    _ => {
                        if let Ok(i) = w.parse::<i64>() {
                            Exp::Int(i)
                        } else if w.contains(['.', 'e', 'E'])
                            && let Ok(f) = w.parse::<f64>()
                        {
                            Exp::Float(f)
                        } else {
                            Exp::Raw(w.to_string())
                        }
                    }
                })
            }
        }
    }
}

fn parse_exp(cell: &str) -> Exp {
    let mut p = P {
        s: cell.as_bytes(),
        i: 0,
    };
    match p.value() {
        Some(v) => {
            p.ws();
            if p.i == p.s.len() {
                v
            } else {
                Exp::Raw(cell.to_string())
            }
        }
        None => Exp::Raw(cell.to_string()),
    }
}

fn exp_to_value(e: &Exp) -> Option<Value> {
    Some(match e {
        Exp::Null => Value::Null,
        Exp::Bool(b) => Value::Bool(*b),
        Exp::Int(i) => Value::Int(*i),
        Exp::Float(f) => Value::Float(*f),
        Exp::Str(s) => Value::String(s.clone()),
        Exp::List(v) => Value::List(v.iter().map(exp_to_value).collect::<Option<_>>()?),
        Exp::Map(m) => Value::Map(
            m.iter()
                .map(|(k, v)| Some((k.clone(), exp_to_value(v)?)))
                .collect::<Option<BTreeMap<_, _>>>()?,
        ),
        _ => return None,
    })
}

fn props_match(want: &[(String, Exp)], got: &BTreeMap<String, Value>, ig: bool) -> bool {
    want.len() == got.len()
        && want
            .iter()
            .all(|(k, e)| got.get(k).is_some_and(|v| matches(e, v, ig)))
}

fn matches(e: &Exp, v: &Value, ignore_list_order: bool) -> bool {
    match (e, v) {
        (Exp::Null, Value::Null) => true,
        (Exp::Bool(a), Value::Bool(b)) => a == b,
        (Exp::Int(a), Value::Int(b)) => a == b,
        (Exp::Float(a), Value::Float(b)) => {
            (a.is_nan() && b.is_nan()) || a == b || (a - b).abs() <= 1e-9 * a.abs().max(1.0)
        }
        (Exp::Str(a), Value::String(b)) => a == b,
        (Exp::List(a), Value::List(b)) => {
            if a.len() != b.len() {
                return false;
            }
            if !ignore_list_order {
                return a.iter().zip(b).all(|(x, y)| matches(x, y, false));
            }
            let mut used = vec![false; b.len()];
            a.iter().all(
                |x| match (0..b.len()).find(|&j| !used[j] && matches(x, &b[j], true)) {
                    Some(j) => {
                        used[j] = true;
                        true
                    }
                    None => false,
                },
            )
        }
        (Exp::Map(a), Value::Map(b)) => props_match(a, b, ignore_list_order),
        (Exp::Node(l, p), Value::Node(n)) => {
            let mut want: Vec<&String> = l.iter().collect();
            let mut got: Vec<&String> = n.labels.iter().collect();
            want.sort();
            got.sort();
            want == got && props_match(p, &n.properties, ignore_list_order)
        }
        (Exp::Rel(t, p), Value::Relationship(r)) => {
            *t == r.rel_type && props_match(p, &r.properties, ignore_list_order)
        }
        (Exp::Path(elems, dirs), Value::Path(p)) => {
            let nodes = elems.iter().step_by(2);
            let rels = elems.iter().skip(1).step_by(2);
            nodes.clone().count() == p.nodes.len()
                && rels.clone().count() == p.relationships.len()
                && nodes
                    .zip(&p.nodes)
                    .all(|(e, n)| matches(e, &Value::Node(n.clone()), ignore_list_order))
                && rels
                    .zip(&p.relationships)
                    .all(|(e, r)| matches(e, &Value::Relationship(r.clone()), ignore_list_order))
                && dirs
                    .iter()
                    .zip(p.nodes.iter().zip(&p.relationships))
                    .all(|(fwd, (n, r))| (r.start == n.id) == *fwd || r.start == r.end)
        }
        (Exp::Raw(s), Value::Temporal(t)) => *s == t.to_string(),
        (Exp::Raw(s), Value::Point(p)) => *s == p.to_string(),
        (Exp::Raw(s), other) => *s == other.to_string(),
        (Exp::Str(s), Value::Temporal(t)) => *s == t.to_string(),
        _ => false,
    }
}

/// Runs scenarios against [`Database`].
#[derive(Debug)]
pub struct CactusEngine {
    scenarios: BTreeMap<String, Scenario>,
    graphs: PathBuf,
}

impl CactusEngine {
    /// Loads every scenario under `features`; `graphs` holds the TCK's named graphs.
    pub fn load(features: &Path, graphs: &Path) -> Result<Self, String> {
        let mut files = Vec::new();
        crate::collect_feature_files(features, &mut files).map_err(|e| e.to_string())?;
        let mut scenarios = BTreeMap::new();
        for f in files {
            let rel = f
                .strip_prefix(features)
                .unwrap_or(&f)
                .to_string_lossy()
                .replace('\\', "/");
            let text = fs::read_to_string(&f).map_err(|e| e.to_string())?;
            for s in extract(&rel, &text) {
                scenarios.insert(s.id.clone(), s);
            }
        }
        Ok(Self {
            scenarios,
            graphs: graphs.to_path_buf(),
        })
    }

    fn run_scenario(&self, sc: &Scenario) -> Outcome {
        let mut db = match Database::open_in_memory() {
            Ok(d) => d,
            Err(e) => return Outcome::Fail(format!("open: {e}")),
        };
        let opts = QueryOptions {
            timeout: Some(Duration::from_secs(10)),
            ..QueryOptions::default()
        };
        let mut params = Params::new();
        let mut query: Option<String> = None;
        let mut result: Option<Result<cactusdb_graph::QueryResult, Error>> = None;
        for step in &sc.steps {
            let t = step.text.as_str();
            if t == "an empty graph" || t == "any graph" {
            } else if let Some(name) = t
                .strip_prefix("the ")
                .and_then(|r| r.strip_suffix(" graph"))
            {
                let path = self.graphs.join(name).join(format!("{name}.cypher"));
                match fs::read_to_string(&path) {
                    Ok(q) => {
                        if let Err(e) = db.execute_with_options(&q, &Params::new(), &opts) {
                            return Outcome::Unsupported(format!("named graph {name}: {e}"));
                        }
                    }
                    Err(_) => return Outcome::Unsupported(format!("named graph {name} not found")),
                }
            } else if t.starts_with("having executed") {
                let q = step.doc.clone().unwrap_or_default();
                if let Err(e) = db.execute_with_options(&q, &Params::new(), &opts) {
                    return Outcome::Unsupported(format!("setup failed: {e}"));
                }
            } else if t.starts_with("parameters are") {
                for row in &step.table {
                    if row.len() == 2 {
                        match exp_to_value(&parse_exp(&row[1])) {
                            Some(v) => {
                                params.insert(row[0].clone(), v);
                            }
                            None => {
                                return Outcome::Unsupported(format!("parameter value {}", row[1]));
                            }
                        }
                    }
                }
            } else if t.starts_with("there exists a procedure") {
                return Outcome::Unsupported("procedures".into());
            } else if t.starts_with("executing query") || t.starts_with("executing control query") {
                query = step.doc.clone();
                let q = query.clone().unwrap_or_default();
                let r = catch_unwind(AssertUnwindSafe(|| {
                    db.execute_with_options(&q, &params, &opts)
                }));
                result = Some(match r {
                    Ok(r) => r,
                    Err(_) => return Outcome::Fail("engine panicked".into()),
                });
            } else if t.starts_with("the result should be empty") {
                match &result {
                    Some(Ok(r)) if r.rows().is_empty() => {}
                    Some(Ok(r)) => {
                        return Outcome::Fail(format!("expected no rows, got {}", r.rows().len()));
                    }
                    Some(Err(e)) => return fail_or_unsupported(e),
                    None => return Outcome::Fail("no query ran".into()),
                }
            } else if t.starts_with("the result should be") {
                let ordered = t.contains("in order");
                let ignore = t.contains("ignoring element order");
                let Some(Ok(r)) = &result else {
                    return match &result {
                        Some(Err(e)) => fail_or_unsupported(e),
                        _ => Outcome::Fail("no result".into()),
                    };
                };
                let Some((header, rows)) = step.table.split_first() else {
                    return Outcome::Fail("no expected table".into());
                };
                let cols = r.columns();
                if header != cols {
                    return Outcome::Fail(format!("columns {cols:?}, expected {header:?}"));
                }
                let want: Vec<Vec<Exp>> = rows
                    .iter()
                    .map(|row| row.iter().map(|c| parse_exp(c)).collect())
                    .collect();
                let got = r.rows();
                if want.len() != got.len() {
                    return Outcome::Fail(format!(
                        "{} rows, expected {}: got {:?}",
                        got.len(),
                        want.len(),
                        got.iter().take(3).collect::<Vec<_>>()
                    ));
                }
                let row_ok = |w: &Vec<Exp>, g: &Vec<Value>| {
                    w.iter().zip(g).all(|(e, v)| matches(e, v, ignore))
                };
                if ordered {
                    if let Some(i) = (0..want.len()).find(|&i| !row_ok(&want[i], &got[i])) {
                        return Outcome::Fail(format!(
                            "row {i} differs: got {:?}, expected {:?}",
                            got[i], want[i]
                        ));
                    }
                } else {
                    let mut used = vec![false; got.len()];
                    for w in &want {
                        match (0..got.len()).find(|&j| !used[j] && row_ok(w, &got[j])) {
                            Some(j) => used[j] = true,
                            None => {
                                return Outcome::Fail(format!(
                                    "no row matches {w:?}; got {:?}",
                                    got.iter().take(4).collect::<Vec<_>>()
                                ));
                            }
                        }
                    }
                }
            } else if t.starts_with("no side effects") {
                if let Some(Ok(r)) = &result {
                    let s = r.stats();
                    if !s.is_empty() {
                        return Outcome::Fail(format!("unexpected side effects {s:?}"));
                    }
                }
            } else if t.starts_with("the side effects should be") {
                let Some(Ok(r)) = &result else {
                    return Outcome::Fail("no result".into());
                };
                let s = r.stats();
                // Every counter is compared: one the scenario does not list must be zero.
                let mut want = [
                    ("+nodes", 0u64, s.nodes_created),
                    ("-nodes", 0, s.nodes_deleted),
                    ("+relationships", 0, s.relationships_created),
                    ("-relationships", 0, s.relationships_deleted),
                    ("+properties", 0, s.properties_set),
                    ("-properties", 0, s.properties_removed),
                    ("+labels", 0, s.labels_added),
                    ("-labels", 0, s.labels_removed),
                ];
                for row in &step.table {
                    let n: u64 = row.get(1).and_then(|x| x.parse().ok()).unwrap_or(0);
                    match want.iter_mut().find(|w| w.0 == row[0]) {
                        Some(w) => w.1 = n,
                        None => {
                            return Outcome::Unsupported(format!("side effect {}", row[0]));
                        }
                    }
                }
                for (name, n, have) in want {
                    if have != n {
                        return Outcome::Fail(format!("{name} was {have}, expected {n}"));
                    }
                }
            } else if t.contains("should be raised") {
                // "a SyntaxError should be raised at compile time: UndefinedVariable"
                let (head, detail) = t.split_once(": ").unwrap_or((t, ""));
                let category = head
                    .trim_start_matches("a ")
                    .trim_start_matches("an ")
                    .split(' ')
                    .next()
                    .unwrap_or("");
                match &result {
                    Some(Err(e)) => {
                        if matches!(e, Error::UnsupportedSyntax { .. } | Error::Unsupported(_)) {
                            return Outcome::Unsupported(format!("{e}"));
                        }
                        let d = e.detail().unwrap_or("");
                        if d == detail
                            || detail == "*"
                            || (detail.is_empty() && e.class() == Some(category))
                        {
                            // detail matches
                        } else {
                            return Outcome::Fail(format!(
                                "expected {category}: {detail}; got {e}"
                            ));
                        }
                    }
                    Some(Ok(_)) => {
                        return Outcome::Fail(format!(
                            "expected {category}: {detail}, but the query succeeded"
                        ));
                    }
                    None => return Outcome::Fail("no query ran".into()),
                }
            } else {
                return Outcome::Unsupported(format!("step: {t}"));
            }
        }
        let _ = query;
        Outcome::Pass
    }
}

fn fail_or_unsupported(e: &Error) -> Outcome {
    if matches!(e, Error::UnsupportedSyntax { .. } | Error::Unsupported(_)) {
        Outcome::Unsupported(e.to_string())
    } else {
        Outcome::Fail(format!("query failed: {e}"))
    }
}

impl Engine for CactusEngine {
    fn run(&mut self, scenario: &ScenarioRef) -> Outcome {
        let Some(sc) = self.scenarios.get(&scenario.id).cloned() else {
            return Outcome::Unsupported("scenario not parsed".into());
        };
        match catch_unwind(AssertUnwindSafe(|| self.run_scenario(&sc))) {
            Ok(o) => o,
            Err(_) => Outcome::Fail("panic".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expected_values_parse() {
        assert_eq!(parse_exp("1"), Exp::Int(1));
        assert_eq!(parse_exp("1.5E3"), Exp::Float(1500.0));
        assert_eq!(parse_exp("'a\\'b'"), Exp::Str("a'b".into()));
        assert_eq!(
            parse_exp("[1, 'x', null]"),
            Exp::List(vec![Exp::Int(1), Exp::Str("x".into()), Exp::Null])
        );
        assert_eq!(
            parse_exp("(:A:B {n: 1})"),
            Exp::Node(
                vec!["A".into(), "B".into()],
                vec![("n".into(), Exp::Int(1))]
            )
        );
        assert!(matches!(parse_exp("[:T {w: 2}]"), Exp::Rel(t, _) if t == "T"));
        assert!(
            matches!(parse_exp("<(:A)-[:T]->(:B)<-[:U]-(:C)>"), Exp::Path(e, d) if e.len() == 5 && d == [true, false])
        );
        assert_eq!(parse_exp("2015-07-21"), Exp::Raw("2015-07-21".into()));
    }

    #[test]
    fn outlines_expand_with_substitution() {
        let text = "Feature: x\n\n  Scenario Outline: o\n    When executing query:\n      \"\"\"\n      RETURN <v>\n      \"\"\"\n    Then the result should be empty\n\n    Examples:\n      | v |\n      | 1 |\n      | 2 |\n";
        let sc = extract("f.feature", text);
        assert_eq!(sc.len(), 2);
        assert_eq!(sc[1].steps[0].doc.as_deref(), Some("RETURN 2"));
        assert_eq!(sc[1].id, "f.feature::o#2");
    }
}
