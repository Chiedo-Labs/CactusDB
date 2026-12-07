//! Front-end conformance: every TCK query must parse and survive a print/re-parse round trip,
//! every scenario that expects a *compile-time* error must produce exactly that error class from
//! the parser or the semantic analysis, and every other query must be accepted.
//!
//! Queries are extracted with a small line scanner instead of the Gherkin crate so that the few
//! feature files the Gherkin parser rejects are still covered.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use cactusdb_cypher::{
    AnalyzeOptions, ProcedureSig, StaticType, analyze_with_source, parse, structural_debug,
    to_cypher,
};

/// What kind of step a query came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryKind {
    /// `Given having executed:`: graph setup.
    Setup,
    /// `When executing query:`: the query under test.
    Query,
    /// `And executing control query:`.
    Control,
}

/// An error the scenario expects, such as `a SyntaxError should be raised at compile time:
/// UndefinedVariable`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    /// `SyntaxError`, `TypeError`, `ParameterMissing`, ...
    pub category: String,
    /// `compile time` or `runtime`.
    pub phase: String,
    /// The detail name, for example `UndefinedVariable`.
    pub detail: String,
}

/// A procedure declared by a scenario (`there exists a procedure ...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcedureDecl {
    /// Dotted name.
    pub name: String,
    /// `(name, type)` inputs.
    pub inputs: Vec<(String, String)>,
    /// `(name, type)` outputs.
    pub outputs: Vec<(String, String)>,
}

/// One query of one scenario (outline rows are expanded).
#[derive(Debug, Clone)]
pub struct FrontendCase {
    /// Scenario id, as in [`crate::scenario_id`].
    pub id: String,
    /// The query text.
    pub query: String,
    /// Where it came from.
    pub kind: QueryKind,
    /// The error this query is expected to produce (only on the last `Query` of a scenario).
    pub expected: Option<Expected>,
    /// Parameter names declared by the scenario.
    pub parameters: BTreeSet<String>,
    /// Procedures declared by the scenario.
    pub procedures: Vec<ProcedureDecl>,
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

fn parse_fields(s: &str) -> Vec<(String, String)> {
    s.split(',')
        .filter(|p| !p.trim().is_empty())
        .filter_map(|p| {
            let (n, t) = p.split_once("::")?;
            Some((n.trim().to_string(), t.trim().to_string()))
        })
        .collect()
}

fn parse_procedure(rest: &str) -> Option<ProcedureDecl> {
    let rest = rest.trim().trim_end_matches(':').trim();
    let (name, tail) = rest.split_once('(')?;
    let (inputs, outputs) = tail.split_once(")")?;
    let outputs = outputs.trim().strip_prefix("::")?.trim();
    let outputs = outputs.strip_prefix('(')?.strip_suffix(')')?;
    Some(ProcedureDecl {
        name: name.trim().to_string(),
        inputs: parse_fields(inputs),
        outputs: parse_fields(outputs),
    })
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

/// Extracts every query of a feature file.
pub fn extract_feature(feature: &str, text: &str) -> Vec<FrontendCase> {
    let lines: Vec<&str> = text.lines().collect();
    let starts: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.trim_start().starts_with("Scenario"))
        .map(|(i, _)| i)
        .collect();
    let mut out = Vec::new();
    for (k, &a) in starts.iter().enumerate() {
        let b = starts.get(k + 1).copied().unwrap_or(lines.len());
        let block = &lines[a..b];
        let head = block[0].trim();
        let name = head.split_once(':').map_or("", |x| x.1).trim().to_string();
        let outline = head.starts_with("Scenario Outline") || head.starts_with("Scenario Template");
        // Example rows.
        let mut rows: Vec<Option<BTreeMap<String, String>>> = vec![None];
        if outline {
            rows.clear();
            let mut i = 0;
            while i < block.len() {
                if block[i].trim().starts_with("Examples") {
                    let mut table: Vec<Vec<String>> = Vec::new();
                    i += 1;
                    while i < block.len() {
                        let t = block[i].trim();
                        if t.starts_with('|') {
                            table.push(cells(t));
                        } else if !(t.is_empty() || t.starts_with('#')) {
                            break;
                        }
                        i += 1;
                    }
                    if let Some((hdr, body)) = table.split_first() {
                        for r in body {
                            rows.push(Some(hdr.iter().cloned().zip(r.iter().cloned()).collect()));
                        }
                    }
                    continue;
                }
                i += 1;
            }
        }
        for (n, row) in rows.iter().enumerate() {
            let id = crate::scenario_id(feature, &name, row.as_ref().map(|_| n + 1));
            let mut cases: Vec<FrontendCase> = Vec::new();
            let mut params = BTreeSet::new();
            let mut procs = Vec::new();
            let mut expected: Option<Expected> = None;
            let mut i = 0;
            while i < block.len() {
                let Some(step) = step_text(block[i]) else {
                    i += 1;
                    continue;
                };
                let query_kind = if step.starts_with("having executed:") {
                    Some(QueryKind::Setup)
                } else if step.starts_with("executing query:") {
                    Some(QueryKind::Query)
                } else if step.starts_with("executing control query:") {
                    Some(QueryKind::Control)
                } else {
                    None
                };
                if let Some(kind) = query_kind
                    && block.get(i + 1).is_some_and(|l| l.trim() == "\"\"\"")
                {
                    let indent = block[i + 1].len() - block[i + 1].trim_start().len();
                    let mut j = i + 2;
                    let mut q: Vec<&str> = Vec::new();
                    while j < block.len() && block[j].trim() != "\"\"\"" {
                        let l = block[j];
                        q.push(
                            if l.len() >= indent
                                && l.is_char_boundary(indent)
                                && l[..indent].trim().is_empty()
                            {
                                &l[indent..]
                            } else {
                                l.trim_start()
                            },
                        );
                        j += 1;
                    }
                    let mut query = q.join("\n");
                    if let Some(row) = row {
                        for (k, v) in row {
                            query = query.replace(&format!("<{k}>"), v);
                        }
                    }
                    cases.push(FrontendCase {
                        id: id.clone(),
                        query,
                        kind,
                        expected: None,
                        parameters: BTreeSet::new(),
                        procedures: Vec::new(),
                    });
                    i = j + 1;
                    continue;
                }
                if step.starts_with("parameters are:") {
                    i += 1;
                    while i < block.len() && block[i].trim().starts_with('|') {
                        if let Some(n) = cells(block[i]).first() {
                            params.insert(n.clone());
                        }
                        i += 1;
                    }
                    continue;
                }
                if let Some(rest) = step.strip_prefix("there exists a procedure ")
                    && let Some(p) = parse_procedure(rest)
                {
                    procs.push(p);
                }
                if let Some(rest) = step.strip_prefix("a ")
                    && let Some((category, tail)) = rest.split_once(" should be raised at ")
                    && let Some((phase, detail)) = tail.split_once(": ")
                {
                    expected = Some(Expected {
                        category: category.to_string(),
                        phase: phase.to_string(),
                        detail: detail.trim().to_string(),
                    });
                }
                i += 1;
            }
            // The error belongs to the last query under test.
            if let (Some(e), Some(last)) = (
                expected,
                cases.iter_mut().rev().find(|c| c.kind == QueryKind::Query),
            ) {
                last.expected = Some(e);
            }
            for c in &mut cases {
                c.parameters = params.clone();
                c.procedures = procs.clone();
            }
            out.extend(cases);
        }
    }
    out
}

/// Extracts the queries of every feature file under `dir`.
pub fn extract_all(dir: &Path) -> Result<Vec<FrontendCase>, String> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for e in fs::read_dir(dir)? {
            let p = e?.path();
            if p.is_dir() {
                walk(&p, out)?;
            } else if p.extension().is_some_and(|x| x == "feature") {
                out.push(p);
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(dir, &mut files).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    files.sort();
    let mut cases = Vec::new();
    for f in files {
        let rel = f
            .strip_prefix(dir)
            .unwrap_or(&f)
            .to_string_lossy()
            .replace('\\', "/");
        let text = fs::read_to_string(&f).map_err(|e| format!("cannot read {rel}: {e}"))?;
        cases.extend(extract_feature(&rel, &text));
    }
    Ok(cases)
}

fn static_type(t: &str) -> StaticType {
    match t.trim().trim_end_matches('?').to_ascii_uppercase().as_str() {
        "INTEGER" => StaticType::Integer,
        "FLOAT" => StaticType::Float,
        "NUMBER" => StaticType::Number,
        "STRING" => StaticType::String,
        "BOOLEAN" => StaticType::Boolean,
        "MAP" => StaticType::Map,
        "LIST" => StaticType::List,
        "NODE" => StaticType::Node,
        "RELATIONSHIP" => StaticType::Relationship,
        "PATH" => StaticType::Path,
        _ => StaticType::Any,
    }
}

/// What went wrong with one case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// The query is valid but the parser rejected it.
    ParseFailure(String),
    /// Printing and re-parsing changed the tree or failed.
    RoundTrip(String),
    /// A compile-time error was expected but the query was accepted.
    MissedError(String),
    /// A compile-time error was expected, with a different class.
    WrongClass {
        /// What the TCK expects.
        want: String,
        /// What the front end reported.
        got: String,
    },
    /// The query is valid (or fails only at run time) but analysis rejected it.
    FalsePositive(String),
}

/// Results of [`check_frontend`].
#[derive(Debug, Default)]
pub struct FrontendReport {
    /// Queries checked.
    pub queries: usize,
    /// Cases that expect a compile-time error.
    pub expected_errors: usize,
    /// Of those, how many produced exactly the expected class.
    pub correct_errors: usize,
    /// Queries that parsed.
    pub parsed: usize,
    /// Problems found: `(scenario id, query, problem)`.
    pub problems: Vec<(String, String, Problem)>,
}

fn options_for(case: &FrontendCase) -> AnalyzeOptions {
    let mut o = AnalyzeOptions::default();
    o.parameters = Some(case.parameters.clone());
    for p in &case.procedures {
        o.procedures.push(ProcedureSig::new(
            p.name.clone(),
            p.inputs
                .iter()
                .map(|(n, t)| (n.clone(), static_type(t)))
                .collect(),
            p.outputs
                .iter()
                .map(|(n, t)| (n.clone(), static_type(t)))
                .collect(),
        ));
    }
    o
}

/// Runs the front end over `cases`.
pub fn check_frontend(cases: &[FrontendCase]) -> FrontendReport {
    let mut r = FrontendReport::default();
    let mut parsed_count = 0;
    for c in cases {
        r.queries += 1;
        let compile_error = c
            .expected
            .as_ref()
            .filter(|e| e.phase == "compile time" && c.kind == QueryKind::Query);
        if compile_error.is_some() {
            r.expected_errors += 1;
        }
        let mut problem = |p: Problem| r.problems.push((c.id.clone(), c.query.clone(), p));
        let mut parsed = false;
        let outcome = match parse(&c.query) {
            Err(e) => Err(e),
            Ok(ast) => {
                parsed = true;
                let printed = to_cypher(&ast);
                match parse(&printed) {
                    Ok(again) if structural_debug(&again) == structural_debug(&ast) => {}
                    Ok(_) => problem(Problem::RoundTrip(format!("tree changed: {printed}"))),
                    Err(e) => problem(Problem::RoundTrip(format!("{printed}: {e}"))),
                }
                analyze_with_source(&ast, &c.query, &options_for(c)).map(|_| ())
            }
        };
        if parsed {
            parsed_count += 1;
        }
        match (outcome, compile_error) {
            (Ok(()), None) => {}
            (Ok(()), Some(e)) => problem(Problem::MissedError(e.detail.clone())),
            (Err(err), Some(e)) => {
                if err.class.tck_name() == e.detail {
                    r.correct_errors += 1;
                } else {
                    problem(Problem::WrongClass {
                        want: e.detail.clone(),
                        got: err.class.tck_name().to_string(),
                    });
                }
            }
            (Err(err), None) => {
                let parse_problem = matches!(
                    err.kind,
                    cactusdb_cypher::ErrorKind::Syntax | cactusdb_cypher::ErrorKind::Unsupported
                );
                let msg = format!("[{}] {}", err.class.tck_name(), err.message);
                problem(if parse_problem {
                    Problem::ParseFailure(msg)
                } else {
                    Problem::FalsePositive(msg)
                });
            }
        }
    }
    r.parsed = parsed_count;
    r
}

/// Stable 64-bit FNV-1a hash, used to name corpus files.
fn fnv(s: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Writes every distinct query (one file each, named by content hash) to `dir`. This is the
/// seed corpus for the fuzz targets in `fuzz/`.
pub fn export_corpus(cases: &[FrontendCase], dir: &Path) -> std::io::Result<usize> {
    fs::create_dir_all(dir)?;
    let mut seen = BTreeSet::new();
    for c in cases {
        if seen.insert(c.query.clone()) {
            fs::write(dir.join(format!("{:016x}", fnv(&c.query))), &c.query)?;
        }
    }
    Ok(seen.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FEATURE: &str = r#"Feature: F

  Scenario: [1] undefined variable
    Given any graph
    And parameters are:
      | p | 1 |
    When executing query:
      """
      RETURN missing
      """
    Then a SyntaxError should be raised at compile time: UndefinedVariable

  Scenario Outline: [2] outline
    Given any graph
    And there exists a procedure test.proc(in :: INTEGER?) :: (out :: INTEGER?):
      | in | out |
      | 1  | 2   |
    When executing query:
      """
      CALL test.proc(<arg>) YIELD out RETURN out
      """
    Then the result should be, in any order:
      | out |
      | 2   |
    Examples:
      | arg |
      | 1   |
      | 'x' |
"#;

    #[test]
    fn extracts_queries_params_procedures_and_errors() {
        let cases = extract_feature("f.feature", FEATURE);
        assert_eq!(cases.len(), 3);
        assert_eq!(cases[0].query, "RETURN missing");
        assert_eq!(
            cases[0].expected.as_ref().unwrap().detail,
            "UndefinedVariable"
        );
        assert!(cases[0].parameters.contains("p"));
        assert_eq!(cases[1].id, "f.feature::[2] outline#1");
        assert_eq!(cases[2].id, "f.feature::[2] outline#2");
        assert!(cases[2].query.contains("test.proc('x')"));
        assert_eq!(cases[1].procedures[0].name, "test.proc");
        assert_eq!(
            cases[1].procedures[0].inputs,
            [("in".to_string(), "INTEGER?".to_string())]
        );
    }

    #[test]
    fn checks_classes_and_acceptance() {
        let cases = extract_feature("f.feature", FEATURE);
        let report = check_frontend(&cases);
        // Row 2 passes a string to an INTEGER parameter, which the front end rejects, but the
        // scenario does not expect an error: that is reported as a false positive.
        assert_eq!(report.expected_errors, 1);
        assert_eq!(report.correct_errors, 1);
        assert_eq!(report.problems.len(), 1, "{:?}", report.problems);
        assert!(matches!(report.problems[0].2, Problem::FalsePositive(_)));
    }

    #[test]
    fn corpus_export_deduplicates() {
        let cases = extract_feature("f.feature", FEATURE);
        let dir = std::env::temp_dir().join(format!("cactusdb-corpus-{}", std::process::id()));
        let n = export_corpus(&cases, &dir).unwrap();
        assert_eq!(n, 3);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
        fs::remove_dir_all(&dir).unwrap();
    }
}
