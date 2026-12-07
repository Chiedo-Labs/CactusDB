//! Prometheus metrics: a small registry of atomics and the text exposition format.
//!
//! Every label has a fixed, small set of values (message names, error classifications), so label
//! cardinality cannot grow with user input.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use cactusdb_graph::DbStats;

/// Escapes a label value for the text format.
fn label(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

use crate::bolt::status::Classification;

/// Message names counted, in a fixed order.
pub const MESSAGES: [&str; 13] = [
    "HELLO",
    "LOGON",
    "LOGOFF",
    "TELEMETRY",
    "ROUTE",
    "RUN",
    "PULL",
    "DISCARD",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "RESET",
    "GOODBYE",
];

const BUCKETS: [f64; 10] = [0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 10.0, 60.0];

/// A fixed-bucket latency histogram.
#[derive(Debug, Default)]
pub struct Histogram {
    counts: [AtomicU64; BUCKETS.len()],
    total: AtomicU64,
    sum_micros: AtomicU64,
}

impl Histogram {
    /// Records one observation.
    pub fn observe(&self, d: Duration) {
        let s = d.as_secs_f64();
        if let Some(i) = BUCKETS.iter().position(|b| s <= *b) {
            self.counts[i].fetch_add(1, Relaxed);
        }
        self.total.fetch_add(1, Relaxed);
        self.sum_micros
            .fetch_add(d.as_micros().min(u128::from(u64::MAX)) as u64, Relaxed);
    }

    fn render(&self, out: &mut String, name: &str, help: &str) {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} histogram");
        let mut cum = 0;
        for (i, b) in BUCKETS.iter().enumerate() {
            cum += self.counts[i].load(Relaxed);
            let _ = writeln!(out, "{name}_bucket{{le=\"{b}\"}} {cum}");
        }
        let total = self.total.load(Relaxed);
        let _ = writeln!(out, "{name}_bucket{{le=\"+Inf\"}} {total}");
        let _ = writeln!(
            out,
            "{name}_sum {}",
            self.sum_micros.load(Relaxed) as f64 / 1e6
        );
        let _ = writeln!(out, "{name}_count {total}");
    }
}

/// All server metrics.
#[derive(Debug)]
pub struct Metrics {
    started: Instant,
    /// Connections accepted (before any handshake).
    pub connections_accepted: AtomicU64,
    /// Connections closed at once because `max_connections` was reached.
    pub connections_rejected: AtomicU64,
    /// Connections open now.
    pub connections_active: AtomicI64,
    /// Failed TLS handshakes.
    pub tls_handshake_failures: AtomicU64,
    /// Failed Bolt handshakes (bad preamble, no common version, timeout).
    pub bolt_handshake_failures: AtomicU64,
    /// Successful logons.
    pub auth_success: AtomicU64,
    /// Failed logons.
    pub auth_failure: AtomicU64,
    messages: [AtomicU64; MESSAGES.len()],
    queries_ok: AtomicU64,
    queries_failed: [AtomicU64; 3],
    /// Latency of statements.
    pub query_seconds: Histogram,
    /// Explicit transactions begun.
    pub tx_begun: AtomicU64,
    /// Explicit transactions committed.
    pub tx_committed: AtomicU64,
    /// Explicit transactions rolled back (including by a reset or a dropped connection).
    pub tx_rolled_back: AtomicU64,
    /// Bytes read from clients.
    pub bytes_in: AtomicU64,
    /// Bytes written to clients.
    pub bytes_out: AtomicU64,
    /// Records sent.
    pub records_sent: AtomicU64,
    /// Successful certificate reloads.
    pub tls_reload_ok: AtomicU64,
    /// Failed certificate reloads (the previous certificate stays in force).
    pub tls_reload_failed: AtomicU64,
    /// Statements logged as slow.
    pub slow_queries: AtomicU64,
    /// Graphs created.
    pub graphs_created: AtomicU64,
    /// Graphs dropped.
    pub graphs_dropped: AtomicU64,
    /// 1 in development mode.
    pub dev_mode: AtomicU64,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

fn counter(out: &mut String, name: &str, help: &str, v: u64) {
    let _ = writeln!(
        out,
        "# HELP {name} {help}\n# TYPE {name} counter\n{name} {v}"
    );
}

fn gauge(out: &mut String, name: &str, help: &str, v: impl std::fmt::Display) {
    let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {v}");
}

impl Metrics {
    /// A fresh registry.
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            connections_accepted: AtomicU64::new(0),
            connections_rejected: AtomicU64::new(0),
            connections_active: AtomicI64::new(0),
            tls_handshake_failures: AtomicU64::new(0),
            bolt_handshake_failures: AtomicU64::new(0),
            auth_success: AtomicU64::new(0),
            auth_failure: AtomicU64::new(0),
            messages: Default::default(),
            queries_ok: AtomicU64::new(0),
            queries_failed: Default::default(),
            query_seconds: Histogram::default(),
            tx_begun: AtomicU64::new(0),
            tx_committed: AtomicU64::new(0),
            tx_rolled_back: AtomicU64::new(0),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            records_sent: AtomicU64::new(0),
            tls_reload_ok: AtomicU64::new(0),
            tls_reload_failed: AtomicU64::new(0),
            graphs_created: AtomicU64::new(0),
            graphs_dropped: AtomicU64::new(0),
            dev_mode: AtomicU64::new(0),
            slow_queries: AtomicU64::new(0),
        }
    }

    /// Counts one received message.
    pub fn message(&self, name: &str) {
        if let Some(i) = MESSAGES.iter().position(|m| *m == name) {
            self.messages[i].fetch_add(1, Relaxed);
        }
    }

    /// Counts one finished statement.
    pub fn query(&self, outcome: Result<(), Classification>, took: Duration) {
        match outcome {
            Ok(()) => self.queries_ok.fetch_add(1, Relaxed),
            Err(c) => self.queries_failed[c as usize].fetch_add(1, Relaxed),
        };
        self.query_seconds.observe(took);
    }

    /// Statements that succeeded.
    pub fn queries_ok(&self) -> u64 {
        self.queries_ok.load(Relaxed)
    }

    /// Statements that failed with `c`.
    pub fn queries_failed(&self, c: Classification) -> u64 {
        self.queries_failed[c as usize].load(Relaxed)
    }

    /// The Prometheus text exposition, including the database's own gauges.
    pub fn render(&self, graphs: &[(String, DbStats)]) -> String {
        let mut o = String::with_capacity(4096);
        gauge(
            &mut o,
            "cactusdb_uptime_seconds",
            "Seconds since the server started.",
            self.started.elapsed().as_secs(),
        );
        counter(
            &mut o,
            "cactusdb_connections_accepted_total",
            "Connections accepted.",
            self.connections_accepted.load(Relaxed),
        );
        counter(
            &mut o,
            "cactusdb_connections_rejected_total",
            "Connections refused because the connection limit was reached.",
            self.connections_rejected.load(Relaxed),
        );
        gauge(
            &mut o,
            "cactusdb_connections_active",
            "Connections open now.",
            self.connections_active.load(Relaxed),
        );
        counter(
            &mut o,
            "cactusdb_tls_handshake_failures_total",
            "Failed TLS handshakes.",
            self.tls_handshake_failures.load(Relaxed),
        );
        counter(
            &mut o,
            "cactusdb_bolt_handshake_failures_total",
            "Failed Bolt handshakes.",
            self.bolt_handshake_failures.load(Relaxed),
        );
        counter(
            &mut o,
            "cactusdb_auth_success_total",
            "Successful logons.",
            self.auth_success.load(Relaxed),
        );
        counter(
            &mut o,
            "cactusdb_auth_failure_total",
            "Failed logons.",
            self.auth_failure.load(Relaxed),
        );
        let _ = writeln!(
            o,
            "# HELP cactusdb_messages_total Bolt messages received.\n# TYPE cactusdb_messages_total counter"
        );
        for (i, m) in MESSAGES.iter().enumerate() {
            let _ = writeln!(
                o,
                "cactusdb_messages_total{{message=\"{m}\"}} {}",
                self.messages[i].load(Relaxed)
            );
        }
        let _ = writeln!(
            o,
            "# HELP cactusdb_queries_total Statements run, by outcome.\n# TYPE cactusdb_queries_total counter"
        );
        let _ = writeln!(
            o,
            "cactusdb_queries_total{{outcome=\"ok\"}} {}",
            self.queries_ok()
        );
        for c in [
            Classification::Client,
            Classification::Transient,
            Classification::Database,
        ] {
            let _ = writeln!(
                o,
                "cactusdb_queries_total{{outcome=\"{}_error\"}} {}",
                c.label(),
                self.queries_failed(c)
            );
        }
        self.query_seconds.render(
            &mut o,
            "cactusdb_query_duration_seconds",
            "Statement latency.",
        );
        counter(
            &mut o,
            "cactusdb_slow_queries_total",
            "Statements slower than the slow-query threshold.",
            self.slow_queries.load(Relaxed),
        );
        counter(
            &mut o,
            "cactusdb_transactions_begun_total",
            "Explicit transactions begun.",
            self.tx_begun.load(Relaxed),
        );
        counter(
            &mut o,
            "cactusdb_transactions_committed_total",
            "Explicit transactions committed.",
            self.tx_committed.load(Relaxed),
        );
        counter(
            &mut o,
            "cactusdb_transactions_rolled_back_total",
            "Explicit transactions rolled back.",
            self.tx_rolled_back.load(Relaxed),
        );
        counter(
            &mut o,
            "cactusdb_bytes_received_total",
            "Bytes read from clients.",
            self.bytes_in.load(Relaxed),
        );
        counter(
            &mut o,
            "cactusdb_bytes_sent_total",
            "Bytes written to clients.",
            self.bytes_out.load(Relaxed),
        );
        counter(
            &mut o,
            "cactusdb_records_sent_total",
            "Result records sent.",
            self.records_sent.load(Relaxed),
        );
        let _ = writeln!(
            o,
            "# HELP cactusdb_tls_reloads_total Certificate reloads, by result.\n# TYPE cactusdb_tls_reloads_total counter"
        );
        let _ = writeln!(
            o,
            "cactusdb_tls_reloads_total{{result=\"ok\"}} {}",
            self.tls_reload_ok.load(Relaxed)
        );
        let _ = writeln!(
            o,
            "cactusdb_tls_reloads_total{{result=\"error\"}} {}",
            self.tls_reload_failed.load(Relaxed)
        );
        gauge(
            &mut o,
            "cactusdb_graphs",
            "Named graphs on this server.",
            graphs.len(),
        );
        let g =
            |o: &mut String, name: &str, help: &str, kind: &str, f: &dyn Fn(&DbStats) -> String| {
                let _ = writeln!(o, "# HELP {name} {help}\n# TYPE {name} {kind}");
                for (graph, st) in graphs {
                    let _ = writeln!(o, "{name}{{graph=\"{}\"}} {}", label(graph), f(st));
                }
            };
        g(
            &mut o,
            "cactusdb_graph_nodes",
            "Live nodes in the newest committed version.",
            "gauge",
            &|s| s.nodes.to_string(),
        );
        g(
            &mut o,
            "cactusdb_graph_relationships",
            "Live relationships in the newest committed version.",
            "gauge",
            &|s| s.relationships.to_string(),
        );
        g(
            &mut o,
            "cactusdb_last_committed_lsn",
            "Sequence number of the newest committed transaction.",
            "gauge",
            &|s| s.lsn.to_string(),
        );
        g(
            &mut o,
            "cactusdb_commits_total",
            "Transactions committed since start.",
            "counter",
            &|s| s.commits.to_string(),
        );
        g(
            &mut o,
            "cactusdb_delta_entries",
            "Delta entries awaiting a merge.",
            "gauge",
            &|s| s.delta_entries.to_string(),
        );
        g(
            &mut o,
            "cactusdb_wal_segments",
            "Write-ahead-log segment files.",
            "gauge",
            &|s| s.wal_segments.to_string(),
        );
        g(
            &mut o,
            "cactusdb_write_queue_length",
            "Writers waiting for the write latch.",
            "gauge",
            &|s| s.queued_writers.to_string(),
        );
        g(
            &mut o,
            "cactusdb_write_evictions_total",
            "Write transactions evicted from the latch.",
            "counter",
            &|s| s.evictions.to_string(),
        );
        g(
            &mut o,
            "cactusdb_write_rejected_total",
            "Writers refused (queue full) or timed out at the latch.",
            "counter",
            &|s| s.writes_rejected.to_string(),
        );
        g(
            &mut o,
            "cactusdb_write_wait_seconds_total",
            "Time writers spent waiting for the write latch.",
            "counter",
            &|s| s.write_wait_total.as_secs_f64().to_string(),
        );
        g(
            &mut o,
            "cactusdb_commit_seconds_total",
            "Time commits took from start to acknowledgement.",
            "counter",
            &|s| s.commit_time_total.as_secs_f64().to_string(),
        );
        g(
            &mut o,
            "cactusdb_wal_fsyncs_total",
            "fsync calls on the write-ahead log; commits per fsync is the group-commit factor.",
            "counter",
            &|s| s.fsyncs.to_string(),
        );
        g(
            &mut o,
            "cactusdb_staged_versions",
            "Versions committed but not yet visible (waiting for their fsync).",
            "gauge",
            &|s| s.staged_versions.to_string(),
        );
        g(
            &mut o,
            "cactusdb_pinned_snapshots",
            "Snapshots pinned by readers right now.",
            "gauge",
            &|s| s.pinned_snapshots.to_string(),
        );
        g(
            &mut o,
            "cactusdb_oldest_snapshot_age_seconds",
            "Age of the oldest pinned snapshot (the memory an old reader pins).",
            "gauge",
            &|s| s.oldest_snapshot_age.as_secs_f64().to_string(),
        );
        g(
            &mut o,
            "cactusdb_oldest_snapshot_lag_commits",
            "Commits the oldest pinned snapshot is behind the newest version.",
            "gauge",
            &|s| s.oldest_snapshot_lag.to_string(),
        );
        g(
            &mut o,
            "cactusdb_snapshots_killed_total",
            "Readers killed by the snapshot memory policy.",
            "counter",
            &|s| s.snapshots_killed.to_string(),
        );
        g(
            &mut o,
            "cactusdb_checkpoint_failed",
            "1 if the last background checkpoint failed.",
            "gauge",
            &|s| u8::from(s.last_checkpoint_error.is_some()).to_string(),
        );
        counter(
            &mut o,
            "cactusdb_graphs_created_total",
            "Graphs created by CREATE GRAPH or automatic creation.",
            self.graphs_created.load(Relaxed),
        );
        counter(
            &mut o,
            "cactusdb_graphs_dropped_total",
            "Graphs dropped by DROP GRAPH.",
            self.graphs_dropped.load(Relaxed),
        );
        gauge(
            &mut o,
            "cactusdb_dev_mode",
            "1 if the server runs in development mode (no authentication, plain text allowed).",
            self.dev_mode.load(Relaxed),
        );
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats() -> Vec<(String, DbStats)> {
        vec![(
            "cactusdb".into(),
            cactusdb_graph::Database::open_in_memory().unwrap().stats(),
        )]
    }

    #[test]
    fn counters_and_the_histogram_render_in_the_text_format() {
        let m = Metrics::new();
        m.message("RUN");
        m.message("RUN");
        m.message("NOPE"); // unknown names are ignored, not new label values
        m.query(Ok(()), Duration::from_millis(3));
        m.query(Err(Classification::Client), Duration::from_secs(2));
        m.connections_active.fetch_add(2, Relaxed);
        let text = m.render(&stats());
        assert!(text.contains("cactusdb_messages_total{message=\"RUN\"} 2"));
        assert!(!text.contains("NOPE"));
        assert!(text.contains("cactusdb_queries_total{outcome=\"ok\"} 1"));
        assert!(text.contains("cactusdb_queries_total{outcome=\"client_error\"} 1"));
        assert!(text.contains("cactusdb_query_duration_seconds_bucket{le=\"0.005\"} 1"));
        assert!(text.contains("cactusdb_query_duration_seconds_bucket{le=\"+Inf\"} 2"));
        assert!(text.contains("cactusdb_query_duration_seconds_count 2"));
        assert!(text.contains("cactusdb_connections_active 2"));
        assert!(text.contains("cactusdb_graph_nodes{graph=\"cactusdb\"} 0"));
        assert!(text.contains("cactusdb_pinned_snapshots{graph=\"cactusdb\"} 0"));
        // every sample line is `name{labels} value` with a numeric value
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let v = line.rsplit(' ').next().unwrap();
            assert!(v.parse::<f64>().is_ok(), "{line}");
        }
    }

    #[test]
    fn histogram_buckets_are_cumulative() {
        let h = Histogram::default();
        for ms in [1, 4, 8, 400, 70_000] {
            h.observe(Duration::from_millis(ms));
        }
        let mut s = String::new();
        h.render(&mut s, "x", "h");
        assert!(s.contains("x_bucket{le=\"0.001\"} 1"));
        assert!(s.contains("x_bucket{le=\"0.01\"} 3"));
        assert!(s.contains("x_bucket{le=\"0.5\"} 4"));
        assert!(s.contains("x_bucket{le=\"60\"} 4"));
        assert!(s.contains("x_bucket{le=\"+Inf\"} 5"));
    }
}
