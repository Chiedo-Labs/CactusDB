//! openCypher TCK discovery, a pluggable engine interface, and the allow-list ratchet.
//!
//! The [`frontend`] module checks the Cypher front end (parser and semantic analysis) against
//! every query and every expected compile-time error of the TCK, independent of any engine.

#[cfg(feature = "engine")]
pub mod engine;
pub mod frontend;

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use gherkin::{Feature, GherkinEnv, Scenario};

/// One runnable scenario (a plain scenario, or one row of an outline's examples).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioRef {
    /// Stable identifier, see [`scenario_id`].
    pub id: String,
    /// Feature file path relative to the features directory.
    pub feature: String,
    /// Scenario name as written in the feature file.
    pub name: String,
}

/// Result of running one scenario.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail(String),
    /// The engine does not support what the scenario needs yet. Counts as not passing.
    Unsupported(String),
}

/// The interface the TCK runner needs from an engine under test.
pub trait Engine {
    /// Runs one scenario end to end (graph setup, query, result check) and reports the outcome.
    fn run(&mut self, scenario: &ScenarioRef) -> Outcome;
}

/// Engine used at the very initial stages: nothing is implemented, so everything is unsupported (a 0% baseline).
#[derive(Debug, Default)]
pub struct NullEngine;

impl Engine for NullEngine {
    fn run(&mut self, _scenario: &ScenarioRef) -> Outcome {
        Outcome::Unsupported("no query engine yet".to_string())
    }
}

/// Builds the stable scenario identifier: `<feature path>::<name>` plus `#<n>` for outline rows.
pub fn scenario_id(feature: &str, name: &str, example_row: Option<usize>) -> String {
    match example_row {
        Some(n) => format!("{feature}::{name}#{n}"),
        None => format!("{feature}::{name}"),
    }
}

pub(crate) fn collect_feature_files(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_feature_files(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "feature") {
            out.push(path);
        }
    }
    Ok(())
}

/// Number of runnable scenarios a Gherkin scenario expands to.
fn expansion(scenario: &Scenario) -> Vec<Option<usize>> {
    let rows: usize = scenario
        .examples
        .iter()
        .filter_map(|e| e.table.as_ref())
        .map(|t| t.rows.len().saturating_sub(1)) // first row is the header
        .sum();
    if scenario.examples.is_empty() {
        vec![None]
    } else {
        (1..=rows).map(Some).collect()
    }
}

/// Everything found by [`discover`].
#[derive(Debug, Default)]
pub struct Discovery {
    /// All runnable scenarios, sorted by id.
    pub scenarios: Vec<ScenarioRef>,
    /// Feature files the Gherkin parser rejected; their scenarios were found with the lexical
    /// fallback scanner instead (so that the ratchet never silently loses scenarios).
    pub fallback_features: Vec<String>,
}

/// Lexical fallback: finds scenario names and expands outlines by counting example rows.
///
/// Used only when the Gherkin parser rejects a file. Some TCK files contain table cells with
/// heavy backslash escaping that the parser crate does not accept.
fn lexical_scenarios(text: &str) -> Vec<(String, Option<usize>)> {
    let mut out: Vec<(String, Option<usize>)> = Vec::new();
    // (name, is_outline, example rows seen)
    let mut current: Option<(String, bool, usize)> = None;
    let mut header_pending = false;
    let mut in_examples = false;
    let flush = |cur: &mut Option<(String, bool, usize)>,
                 out: &mut Vec<(String, Option<usize>)>| {
        if let Some((name, outline, rows)) = cur.take() {
            if outline {
                out.extend((1..=rows).map(|n| (name.clone(), Some(n))));
            } else {
                out.push((name, None));
            }
        }
    };
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('#') {
            continue;
        }
        let outline_kw = ["Scenario Outline:", "Scenario Template:"]
            .iter()
            .find_map(|k| t.strip_prefix(k));
        if let Some(name) = outline_kw {
            flush(&mut current, &mut out);
            current = Some((name.trim().to_string(), true, 0));
            header_pending = false;
            in_examples = false;
        } else if let Some(name) = t.strip_prefix("Scenario:") {
            flush(&mut current, &mut out);
            current = Some((name.trim().to_string(), false, 0));
            header_pending = false;
            in_examples = false;
        } else if t.starts_with("Examples:") || t.starts_with("Scenarios:") {
            header_pending = true;
            in_examples = true;
        } else if t.starts_with('|') && in_examples && current.as_ref().is_some_and(|c| c.1) {
            if header_pending {
                header_pending = false; // header row of an examples table
            } else if let Some(c) = current.as_mut() {
                c.2 += 1;
            }
        }
    }
    flush(&mut current, &mut out);
    out
}

/// Discovers all scenarios under `features_dir`.
pub fn discover(features_dir: &Path) -> Result<Discovery, String> {
    let mut files = Vec::new();
    collect_feature_files(features_dir, &mut files)
        .map_err(|e| format!("cannot read {}: {e}", features_dir.display()))?;
    files.sort();
    let mut found = Discovery::default();
    for path in files {
        let rel = path
            .strip_prefix(features_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        match Feature::parse_path(&path, GherkinEnv::default()) {
            Ok(feature) => {
                let rule_scenarios = feature.rules.iter().flat_map(|r| r.scenarios.iter());
                for scenario in feature.scenarios.iter().chain(rule_scenarios) {
                    for row in expansion(scenario) {
                        found.scenarios.push(ScenarioRef {
                            id: scenario_id(&rel, &scenario.name, row),
                            feature: rel.clone(),
                            name: scenario.name.clone(),
                        });
                    }
                }
            }
            Err(_) => {
                let text =
                    fs::read_to_string(&path).map_err(|e| format!("cannot read {rel}: {e}"))?;
                found.fallback_features.push(rel.clone());
                for (name, row) in lexical_scenarios(&text) {
                    found.scenarios.push(ScenarioRef {
                        id: scenario_id(&rel, &name, row),
                        feature: rel.clone(),
                        name,
                    });
                }
            }
        }
    }
    found.scenarios.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(found)
}

/// Reads an allow-list file: one scenario id per line; blank lines and `#` comments are ignored.
pub fn read_allowlist(path: &Path) -> io::Result<BTreeSet<String>> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(e),
    };
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect())
}

/// Writes an allow-list file with a header comment, ids sorted.
pub fn write_allowlist(path: &Path, ids: &BTreeSet<String>) -> io::Result<()> {
    let mut text = String::from(
        "# TCK allow-list ratchet: scenarios that must pass.\n\
         # Entries are only ever added by `cactusdb-tck run --update-allowlist`.\n\
         # Removing an entry is a deliberate edit that needs review.\n",
    );
    for id in ids {
        text.push_str(id);
        text.push('\n');
    }
    fs::write(path, text)
}

/// Aggregate results of a run.
#[derive(Debug, Default)]
pub struct Report {
    pub total: usize,
    pub passed: BTreeSet<String>,
    pub failed: Vec<(String, String)>,
    pub unsupported: usize,
    /// Unsupported scenarios with the reason.
    pub unsupported_list: Vec<(String, String)>,
}

/// Runs all scenarios against `engine`.
pub fn run_all(engine: &mut dyn Engine, scenarios: &[ScenarioRef]) -> Report {
    let mut report = Report {
        total: scenarios.len(),
        ..Report::default()
    };
    for s in scenarios {
        match engine.run(s) {
            Outcome::Pass => {
                report.passed.insert(s.id.clone());
            }
            Outcome::Fail(why) => report.failed.push((s.id.clone(), why)),
            Outcome::Unsupported(why) => {
                report.unsupported += 1;
                report.unsupported_list.push((s.id.clone(), why));
            }
        }
    }
    report
}

/// Ratchet violations: allow-listed scenarios that did not pass or no longer exist.
#[derive(Debug, PartialEq, Eq)]
pub struct Violations {
    pub regressed: Vec<String>,
    pub missing: Vec<String>,
}

/// Checks the allow-list against a report and the discovered scenarios.
pub fn check_ratchet(
    allow: &BTreeSet<String>,
    report: &Report,
    scenarios: &[ScenarioRef],
) -> Violations {
    let existing: BTreeSet<&str> = scenarios.iter().map(|s| s.id.as_str()).collect();
    let mut v = Violations {
        regressed: Vec::new(),
        missing: Vec::new(),
    };
    for id in allow {
        if !existing.contains(id.as_str()) {
            v.missing.push(id.clone());
        } else if !report.passed.contains(id) {
            v.regressed.push(id.clone());
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sref(id: &str) -> ScenarioRef {
        ScenarioRef {
            id: id.into(),
            feature: "f".into(),
            name: "n".into(),
        }
    }

    struct PassAll;
    impl Engine for PassAll {
        fn run(&mut self, _: &ScenarioRef) -> Outcome {
            Outcome::Pass
        }
    }

    #[test]
    fn ids_are_stable() {
        assert_eq!(
            scenario_id("a/b.feature", "[1] x", None),
            "a/b.feature::[1] x"
        );
        assert_eq!(
            scenario_id("a/b.feature", "[1] x", Some(3)),
            "a/b.feature::[1] x#3"
        );
    }

    #[test]
    fn null_engine_is_a_zero_baseline() {
        let scenarios = vec![sref("a"), sref("b")];
        let report = run_all(&mut NullEngine, &scenarios);
        assert_eq!(report.total, 2);
        assert_eq!(report.unsupported, 2);
        assert!(report.passed.is_empty());
    }

    #[test]
    fn ratchet_flags_regressions_and_missing() {
        let scenarios = vec![sref("a"), sref("b")];
        let allow: BTreeSet<String> = ["a", "ghost"].iter().map(|s| s.to_string()).collect();
        let v = check_ratchet(&allow, &run_all(&mut NullEngine, &scenarios), &scenarios);
        assert_eq!(v.regressed, vec!["a".to_string()]);
        assert_eq!(v.missing, vec!["ghost".to_string()]);
        let ok = check_ratchet(&allow, &run_all(&mut PassAll, &scenarios), &scenarios);
        assert!(ok.regressed.is_empty());
    }

    #[test]
    fn lexical_fallback_counts_scenarios_and_outline_rows() {
        let text = "Feature: F\n\n  Scenario: [1] plain\n    Given any graph\n\n  Scenario Outline: [2] outline\n    Given <x>\n    And a table:\n      | a | b |\n      | 1 | 2 |\n    Examples:\n      | x |\n      | 1 |\n      | 2 |\n\n  Scenario: [3] last\n";
        let got = lexical_scenarios(text);
        assert_eq!(
            got,
            vec![
                ("[1] plain".to_string(), None),
                ("[2] outline".to_string(), Some(1)),
                ("[2] outline".to_string(), Some(2)),
                ("[3] last".to_string(), None),
            ]
        );
    }

    #[test]
    fn allowlist_round_trips() {
        let dir = std::env::temp_dir().join(format!("cactusdb-tck-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("allow.txt");
        let ids: BTreeSet<String> = ["x::1", "y::2#3"].iter().map(|s| s.to_string()).collect();
        write_allowlist(&file, &ids).unwrap();
        assert_eq!(read_allowlist(&file).unwrap(), ids);
        assert!(read_allowlist(&dir.join("missing.txt")).unwrap().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }
}
