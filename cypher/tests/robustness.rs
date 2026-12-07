//! Robustness: no panics and no stack overflows on arbitrary input. A deterministic,
//! dependency-free mutation fuzzer runs over the seed queries in the normal test run; the
//! coverage-guided `cargo fuzz` targets live in `fuzz/` and use the same properties.
//!
//! Set `CACTUSDB_MUTATION_ITERS` to run longer (for example `5000000`).

use cactusdb_cypher::*;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const TOKENS: &[&str] = &[
    "MATCH",
    "RETURN",
    "WITH",
    "WHERE",
    "CREATE",
    "MERGE",
    "SET",
    "DELETE",
    "UNWIND",
    "CALL",
    "YIELD",
    "UNION",
    "ORDER BY",
    "SKIP",
    "LIMIT",
    "DISTINCT",
    "AS",
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS NULL",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "EXISTS",
    "(",
    ")",
    "[",
    "]",
    "{",
    "}",
    ",",
    ":",
    ".",
    "..",
    "|",
    "-",
    "->",
    "<-",
    "--",
    "*",
    "+",
    "=",
    "<>",
    "<",
    ">",
    "$p",
    "`x`",
    "'s'",
    "\"d\"",
    "0",
    "9223372036854775808",
    "1e999",
    "0x",
    "\\u",
    "\u{e9}",
    "\u{1F600}",
    "\u{2014}",
    "/*",
    "*/",
    "//",
    ";",
    "\0",
    "\n",
];

fn mutate(rng: &mut Rng, seed: &str, other: &str) -> String {
    let mut s: Vec<char> = seed.chars().collect();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(s.len() + 1);
        match rng.below(7) {
            0 if !s.is_empty() => {
                s.remove(at.min(s.len() - 1));
            }
            1 => {
                for c in TOKENS[rng.below(TOKENS.len())].chars().rev() {
                    s.insert(at, c);
                }
            }
            2 if !s.is_empty() => {
                let a = at.min(s.len() - 1);
                let b = rng.below(s.len());
                s.swap(a, b);
            }
            3 if !s.is_empty() => {
                let a = at.min(s.len() - 1);
                let len = rng.below(8).min(s.len() - a);
                let chunk: Vec<char> = s[a..a + len].to_vec();
                for (i, c) in chunk.into_iter().enumerate() {
                    s.insert(a + len + i, c);
                }
            }
            4 => {
                let o: Vec<char> = other.chars().collect();
                if !o.is_empty() {
                    let a = rng.below(o.len());
                    let len = rng.below(20).min(o.len() - a);
                    for (i, c) in o[a..a + len].iter().enumerate() {
                        s.insert((at + i).min(s.len()), *c);
                    }
                }
            }
            5 => s.truncate(at),
            _ => s.insert(at, char::from_u32(rng.below(0x250) as u32).unwrap_or('?')),
        }
    }
    s.into_iter().collect()
}

/// Everything the front end does with input, none of which may panic.
fn exercise(src: &str) {
    match parse(src) {
        Ok(q) => {
            let printed = to_cypher(&q);
            // Whatever we print must parse again (printing is the parser's inverse).
            let again = parse(&printed);
            assert!(
                again.is_ok(),
                "printed form does not parse\n{src:?}\n=>\n{printed}"
            );
            let _ = analyze_with_source(&q, src, &AnalyzeOptions::default());
            let _ = format!("{q:?}");
        }
        Err(e) => {
            let _ = e.render(src);
            assert!(e.span.start <= src.len() && e.span.end <= src.len() + 1);
        }
    }
    let _ = parse_expression(src);
}

#[test]
fn mutated_queries_never_panic() {
    let seeds: Vec<String> = include_str!("data/queries.txt")
        .split("\n@@@\n")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let iters: usize = std::env::var("CACTUSDB_MUTATION_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40_000);
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut parsed = 0usize;
    for i in 0..iters {
        let seed = &seeds[rng.below(seeds.len())];
        let other = &seeds[rng.below(seeds.len())];
        let m = mutate(&mut rng, seed, other);
        exercise(&m);
        if parse(&m).is_ok() {
            parsed += 1;
        }
        if i % 10_000 == 0 {
            // Progress marker for long runs.
            eprintln!("mutation run: {i}/{iters}");
        }
    }
    // The mutator must still reach interesting (valid) inputs, or the run proves little.
    assert!(
        parsed * 100 / iters >= 3,
        "only {parsed}/{iters} mutants parsed"
    );
}

#[test]
fn hostile_inputs() {
    let big = "(".repeat(100_000);
    for src in [
        "\0",
        "\u{feff}RETURN 1",
        "RETURN '",
        "RETURN `",
        "RETURN $",
        "/*",
        "MATCH (n) RETURN n /*",
        &big,
        &"[".repeat(100_000),
        &"a.".repeat(100_000),
        &format!("RETURN {}", "1,".repeat(50_000) + "1"),
        &format!("MATCH {}", "(a)-->".repeat(20_000) + "(b)"),
        &"RETURN 1 UNION ".repeat(20_000),
        &"WITH 1 AS a ".repeat(20_000),
        &format!("RETURN '{}'", "\\u0041".repeat(50_000)),
        &format!("RETURN {}", "CASE WHEN true THEN 1 ELSE ".repeat(1000)),
    ] {
        exercise(src);
    }
}

#[test]
fn every_prefix_and_suffix_of_the_seeds_is_handled() {
    for q in include_str!("data/queries.txt").split("\n@@@\n") {
        let q = q.trim();
        let idx: Vec<usize> = q.char_indices().map(|(i, _)| i).chain([q.len()]).collect();
        for &i in &idx {
            exercise(&q[..i]);
            exercise(&q[i..]);
        }
    }
}
