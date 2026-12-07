//! The plan as shown by `EXPLAIN` and `PROFILE`.

use std::collections::HashMap;
use std::fmt::Write as _;

use super::card::Est;
use crate::exec::plan::Plan;
use crate::exec::profile::OpStats;

/// One operator of an explained or profiled plan.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanNode {
    /// Operator name, e.g. `NodeIndexSeek`.
    pub operator: String,
    /// Operator arguments: variables, labels, the index used.
    pub details: String,
    /// Rows the optimizer expects the operator to produce.
    pub estimated_rows: f64,
    /// Rows it produced (`PROFILE` only).
    pub rows: Option<u64>,
    /// Store accesses it made: rows scanned, relationships visited, index entries read
    /// (`PROFILE` only).
    pub db_hits: Option<u64>,
    /// Time spent in the operator itself, excluding its inputs, in microseconds (`PROFILE` only).
    pub time_us: Option<u64>,
    /// Inputs.
    pub children: Vec<PlanNode>,
}

fn name_slots(text: &str, names: &HashMap<usize, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' && i + 1 < b.len() && b[i + 1].is_ascii_digit() {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let slot: usize = text[i + 1..j].parse().unwrap_or(usize::MAX);
            match names.get(&slot) {
                Some(n) if !n.is_empty() => out.push_str(n),
                _ => out.push_str(&text[i..j]),
            }
            i = j;
        } else {
            out.push(b[i] as char);
            i += 1;
        }
    }
    out
}

/// Builds the node tree of `plan`. `stats` (indexed in pre-order) adds the profile numbers.
pub(crate) fn describe(
    plan: &Plan,
    est: &mut Est<'_>,
    stats: Option<&[OpStats]>,
    names: &HashMap<usize, String>,
) -> PlanNode {
    fn go(
        p: &Plan,
        est: &mut Est<'_>,
        stats: Option<&[OpStats]>,
        names: &HashMap<usize, String>,
        next_id: &mut usize,
    ) -> PlanNode {
        let id = *next_id;
        *next_id += 1;
        let children: Vec<PlanNode> = p
            .children()
            .into_iter()
            .map(|c| go(c, est, stats, names, next_id))
            .collect();
        let kids: Vec<f64> = children.iter().map(|c| c.estimated_rows).collect();
        let rows = est.rows(p, &kids);
        let text = name_slots(&p.describe(), names);
        let (operator, details) = match text.find('(') {
            Some(i) => (text[..i].to_string(), text[i..].to_string()),
            None => (text, String::new()),
        };
        let s = stats.and_then(|s| s.get(id));
        PlanNode {
            operator,
            details,
            estimated_rows: rows,
            rows: s.map(|s| s.rows),
            db_hits: s.map(|s| s.hits),
            time_us: s.map(|s| s.time.as_micros() as u64),
            children,
        }
    }
    let mut id = 0;
    go(plan, est, stats, names, &mut id)
}

impl PlanNode {
    /// One line per operator, root first, indented by depth, with the row estimate at the end.
    pub fn render_tree(&self) -> String {
        fn walk(n: &PlanNode, depth: usize, out: &mut String) {
            let _ = writeln!(
                out,
                "{}{}{}  (est. rows {})",
                "  ".repeat(depth),
                n.operator,
                n.details,
                format_est(n.estimated_rows)
            );
            for c in &n.children {
                walk(c, depth + 1, out);
            }
        }
        let mut out = String::new();
        walk(self, 0, &mut out);
        out
    }

    /// Renders the tree as a table, root first.
    pub fn render(&self) -> String {
        let profiled = self.rows.is_some();
        let mut lines: Vec<(String, Vec<String>)> = Vec::new();
        fn walk(n: &PlanNode, depth: usize, out: &mut Vec<(String, Vec<String>)>, profiled: bool) {
            let name = format!("{}{}{}", "  ".repeat(depth), n.operator, n.details);
            let mut cols = vec![format_est(n.estimated_rows)];
            if profiled {
                cols.push(n.rows.map_or(String::new(), |r| r.to_string()));
                cols.push(n.db_hits.map_or(String::new(), |r| r.to_string()));
                cols.push(
                    n.time_us
                        .map_or(String::new(), |t| format!("{:.3}", t as f64 / 1000.0)),
                );
            }
            out.push((name, cols));
            for c in &n.children {
                walk(c, depth + 1, out, profiled);
            }
        }
        walk(self, 0, &mut lines, profiled);
        let width = lines
            .iter()
            .map(|(n, _)| n.chars().count())
            .max()
            .unwrap_or(8)
            .max(8);
        let mut out = String::new();
        let head: &[&str] = if profiled {
            &["Est. rows", "Rows", "DB hits", "Time (ms)"]
        } else {
            &["Est. rows"]
        };
        let _ = write!(out, "{:<width$}", "Operator");
        for h in head {
            let _ = write!(out, "  {h:>10}");
        }
        out.push('\n');
        for (n, cols) in lines {
            let _ = write!(out, "{n:<width$}");
            for c in cols {
                let _ = write!(out, "  {c:>10}");
            }
            out.push('\n');
        }
        out
    }
}

fn format_est(x: f64) -> String {
    if x >= 100.0 {
        format!("{x:.0}")
    } else if x >= 1.0 {
        format!("{x:.1}")
    } else {
        format!("{x:.2}")
    }
}
