//! Timing and result reporting (human table on stderr, JSON lines on stdout or a file).

use std::fmt::Write as _;
use std::time::{Duration, Instant};

pub(crate) struct Measurement {
    pub name: String,
    /// What one iteration does, in words.
    pub unit: String,
    pub iters: usize,
    pub min: Duration,
    pub median: Duration,
    pub mean: Duration,
    pub max: Duration,
    /// Work items per iteration (queries, edges, ...), for throughput.
    pub items: u64,
    /// Free-form verified facts (result counts) that make the run auditable.
    pub notes: Vec<(String, String)>,
}

/// Runs `f` for `warmup` discarded iterations and then `iters` timed ones.
pub(crate) fn time<F: FnMut() -> Result<(), String>>(
    name: &str,
    unit: &str,
    items: u64,
    warmup: usize,
    iters: usize,
    mut f: F,
) -> Result<Measurement, String> {
    for _ in 0..warmup {
        f()?;
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t = Instant::now();
        f()?;
        samples.push(t.elapsed());
    }
    samples.sort();
    let total: Duration = samples.iter().sum();
    Ok(Measurement {
        name: name.to_string(),
        unit: unit.to_string(),
        iters,
        min: samples[0],
        median: samples[samples.len() / 2],
        mean: total / samples.len() as u32,
        max: *samples.last().unwrap(),
        items,
        notes: Vec::new(),
    })
}

impl Measurement {
    pub(crate) fn note(mut self, k: &str, v: impl ToString) -> Self {
        self.notes.push((k.to_string(), v.to_string()));
        self
    }

    pub(crate) fn per_second(&self) -> f64 {
        self.items as f64 / self.median.as_secs_f64()
    }

    pub(crate) fn json(&self, meta: &[(String, String)]) -> String {
        let mut s = String::from("{\"suite\":\"micro\"");
        let _ = write!(s, ",\"name\":{}", quote(&self.name));
        let _ = write!(s, ",\"unit\":{}", quote(&self.unit));
        let _ = write!(
            s,
            ",\"iters\":{},\"items_per_iter\":{},\"min_ms\":{:.4},\"median_ms\":{:.4},\"mean_ms\":{:.4},\"max_ms\":{:.4},\"items_per_sec\":{:.1}",
            self.iters,
            self.items,
            ms(self.min),
            ms(self.median),
            ms(self.mean),
            ms(self.max),
            self.per_second()
        );
        for (k, v) in self.notes.iter().chain(meta) {
            let _ = write!(s, ",{}:{}", quote(k), quote(v));
        }
        s.push('}');
        s
    }

    pub(crate) fn row(&self) -> String {
        format!(
            "{:<34} {:>10.3} {:>10.3} {:>10.3} {:>14.0}  {}",
            self.name,
            ms(self.min),
            ms(self.median),
            ms(self.max),
            self.per_second(),
            self.unit
        )
    }
}

pub(crate) fn header() -> String {
    format!(
        "{:<34} {:>10} {:>10} {:>10} {:>14}  unit",
        "benchmark", "min ms", "median ms", "max ms", "items/s (med)"
    )
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
