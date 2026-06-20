//! Live progress counters for an in-flight run.
//!
//! A [`Progress`] is a cheap, cloneable handle over atomic counters. The swarm's
//! hot loop bumps them with relaxed atomic adds (O(1), negligible overhead),
//! while any observer — a Drone's telemetry thread — reads a snapshot without
//! locking.
//!
//! Besides counts, a latency sum (microseconds) and a count of latency-bearing
//! responses are accumulated, so an observer can derive the average response
//! time over any interval as `Δlatency_sum / Δresponse_count` — the basis of
//! the per-endpoint response-time timeline. Live percentiles are deliberately
//! avoided; those are exact only at the end, from the full latency samples.

use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

/// A cloneable handle over a run's live counters (clone is an `Arc` bump).
#[derive(Clone, Default)]
pub struct Progress {
    inner: Arc<Counters>,
}

#[derive(Default)]
struct Counters {
    success: AtomicU64,
    http_error: AtomicU64,
    tcp_error: AtomicU64,
    /// Sum of response latencies in microseconds (success + http_error only;
    /// connection errors and timeouts carry no meaningful latency).
    latency_sum_micros: AtomicU64,
    /// Count of latency-bearing responses (success + http_error).
    response_count: AtomicU64,
}

impl Progress {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a successful response and its latency.
    #[inline]
    pub fn record_success(&self, latency: Duration) {
        self.inner.success.fetch_add(1, Ordering::Relaxed);
        self.add_latency(latency);
    }

    /// Records a response the expectation rejected (HTTP error) and its latency.
    #[inline]
    pub fn record_http_error(&self, latency: Duration) {
        self.inner.http_error.fetch_add(1, Ordering::Relaxed);
        self.add_latency(latency);
    }

    /// Records a connection/protocol error or timeout (no latency sample).
    #[inline]
    pub fn record_tcp_error(&self) {
        self.inner.tcp_error.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    fn add_latency(&self, latency: Duration) {
        self.inner
            .latency_sum_micros
            .fetch_add(latency.as_micros() as u64, Ordering::Relaxed);
        self.inner.response_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Reads the counters into a [`ProgressSnapshot`]. Fields are read
    /// independently rather than atomically together, but since each only ever
    /// increases, a snapshot is at worst a few requests stale — fine at 1 Hz.
    pub fn snapshot(&self) -> ProgressSnapshot {
        ProgressSnapshot {
            success: self.inner.success.load(Ordering::Relaxed),
            http_error: self.inner.http_error.load(Ordering::Relaxed),
            tcp_error: self.inner.tcp_error.load(Ordering::Relaxed),
            latency_sum_micros: self.inner.latency_sum_micros.load(Ordering::Relaxed),
            response_count: self.inner.response_count.load(Ordering::Relaxed),
        }
    }
}

/// A point-in-time read of the counters.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProgressSnapshot {
    pub success: u64,
    pub http_error: u64,
    pub tcp_error: u64,
    pub latency_sum_micros: u64,
    pub response_count: u64,
}

impl ProgressSnapshot {
    /// Responses received (success + HTTP error); excludes connection errors.
    pub fn total(&self) -> u64 {
        self.success + self.http_error
    }

    /// All failures (HTTP errors + connection errors/timeouts).
    pub fn errors(&self) -> u64 {
        self.http_error + self.tcp_error
    }

    /// Average response latency in milliseconds, or 0 with no responses. For an
    /// interval average, take the field-wise delta of two snapshots first.
    pub fn avg_latency_ms(&self) -> f64 {
        if self.response_count == 0 {
            0.0
        } else {
            (self.latency_sum_micros as f64 / self.response_count as f64) / 1000.0
        }
    }
}

/// A registry of per-endpoint [`Progress`] handles, shared between the runner
/// (which creates one per endpoint and hands it to that endpoint's swarm) and
/// an observer (a Drone's telemetry thread, sampling each endpoint per tick).
/// Cloning shares the same underlying map.
#[derive(Clone, Default)]
pub struct ProgressMap {
    inner: Arc<Mutex<BTreeMap<String, Progress>>>,
}

impl ProgressMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the [`Progress`] for `label`, creating it on first use.
    pub fn get_or_create(&self, label: &str) -> Progress {
        self.inner
            .lock()
            .expect("progress map poisoned")
            .entry(label.to_string())
            .or_default()
            .clone()
    }

    /// Snapshots every endpoint's counters, keyed by label.
    pub fn snapshot_all(&self) -> BTreeMap<String, ProgressSnapshot> {
        self.inner
            .lock()
            .expect("progress map poisoned")
            .iter()
            .map(|(k, v)| (k.clone(), v.snapshot()))
            .collect()
    }

    /// Fleet-wide snapshot: the field-wise sum across all endpoints.
    pub fn fleet(&self) -> ProgressSnapshot {
        let m = self.inner.lock().expect("progress map poisoned");
        let mut acc = ProgressSnapshot::default();
        for v in m.values() {
            let s = v.snapshot();
            acc.success += s.success;
            acc.http_error += s.http_error;
            acc.tcp_error += s.tcp_error;
            acc.latency_sum_micros += s.latency_sum_micros;
            acc.response_count += s.response_count;
        }
        acc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn records_and_snapshots() {
        let p = Progress::new();
        p.record_success(ms(20));
        p.record_http_error(ms(40));
        p.record_tcp_error(); // no latency sample

        let s = p.snapshot();
        assert_eq!(s.success, 1);
        assert_eq!(s.http_error, 1);
        assert_eq!(s.tcp_error, 1);
        assert_eq!(s.total(), 2); // success + http_error
        assert_eq!(s.errors(), 2); // http + tcp
        assert_eq!(s.response_count, 2); // tcp error didn't add a latency sample
        assert_eq!(s.latency_sum_micros, 60_000);
        assert!((s.avg_latency_ms() - 30.0).abs() < 1e-9);
    }

    #[test]
    fn empty_snapshot_has_zero_average() {
        assert_eq!(ProgressSnapshot::default().avg_latency_ms(), 0.0);
    }

    #[test]
    fn interval_average_from_snapshot_delta() {
        let p = Progress::new();
        p.record_success(ms(10));
        let first = p.snapshot();
        // Next interval: two slower responses.
        p.record_success(ms(50));
        p.record_success(ms(70));
        let second = p.snapshot();

        let d_sum = second.latency_sum_micros - first.latency_sum_micros;
        let d_cnt = second.response_count - first.response_count;
        let interval_avg_ms = (d_sum as f64 / d_cnt as f64) / 1000.0;
        assert!((interval_avg_ms - 60.0).abs() < 1e-9); // (50 + 70) / 2
    }

    #[test]
    fn progress_map_shares_counters_per_label() {
        let map = ProgressMap::new();
        // Two handles for the same label must share the underlying counters.
        let a = map.get_or_create("GET /x");
        let b = map.get_or_create("GET /x");
        a.record_success(ms(10));
        b.record_success(ms(10));

        let all = map.snapshot_all();
        assert_eq!(all.len(), 1);
        assert_eq!(all["GET /x"].success, 2);
    }

    #[test]
    fn fleet_sums_across_endpoints() {
        let map = ProgressMap::new();
        map.get_or_create("GET /a").record_success(ms(10));
        map.get_or_create("GET /b").record_http_error(ms(30));
        map.get_or_create("GET /b").record_tcp_error();

        let fleet = map.fleet();
        assert_eq!(fleet.success, 1);
        assert_eq!(fleet.http_error, 1);
        assert_eq!(fleet.tcp_error, 1);
        assert_eq!(fleet.response_count, 2);
        assert_eq!(fleet.latency_sum_micros, 40_000);
    }
}
