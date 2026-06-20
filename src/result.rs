//! [`BenchmarkResult`]: the metrics collected for one run (or one endpoint).
//!
//! A result is built up per task, merged per thread, then merged across threads
//! (and, in distributed mode, across drones) via [`AddAssign`]/[`Sum`]. Latency
//! percentiles are computed on demand from the raw samples with a t-digest;
//! counts and error breakdowns are kept exact.

use std::{
    collections::BTreeMap,
    fmt::Display,
    iter::Sum,
    ops::{Add, AddAssign},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tdigest::TDigest;

/// Key used in `tcp_errors` for requests that exceeded the per-request timeout.
pub const TIMEOUT_KEY: &str = "timeout";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkResult {
    pub(crate) success: usize,
    /// Responses the expectation rejected, broken down by HTTP status code.
    pub(crate) http_errors: BTreeMap<u16, usize>,
    /// Connection/protocol failures and timeouts, by short label (the error's
    /// description, or `TIMEOUT_KEY` for timeouts).
    pub(crate) tcp_errors: BTreeMap<String, usize>,
    pub(crate) elapsed: Duration,
    pub(crate) min_time: Duration,
    pub(crate) max_time: Duration,
    /// Latency samples. Only requests that received a response (success or
    /// http_error) contribute one; TCP errors and timeouts don't, as they have
    /// no meaningful latency. So `timings.len() == total_request_count()`.
    pub(crate) timings: Vec<Duration>,
}

impl BenchmarkResult {
    /// Responses received (success + HTTP error); excludes connection errors.
    pub fn total_request_count(&self) -> usize {
        self.success + self.http_error_count()
    }

    /// Throughput over the run's wall-clock duration. Zero before any time has
    /// elapsed.
    pub fn requests_per_second(&self) -> f64 {
        let secs = self.elapsed.as_secs_f64();
        if secs == 0.0 {
            0.0
        } else {
            self.total_request_count() as f64 / secs
        }
    }

    pub fn success_count(&self) -> usize {
        self.success
    }

    pub fn http_error_count(&self) -> usize {
        self.http_errors.values().sum()
    }

    pub fn tcp_error_count(&self) -> usize {
        self.tcp_errors.values().sum()
    }

    pub fn error_count(&self) -> usize {
        self.http_error_count() + self.tcp_error_count()
    }

    /// HTTP status code -> count, for responses the expectation rejected.
    pub fn http_errors(&self) -> &BTreeMap<u16, usize> {
        &self.http_errors
    }

    /// Error label -> count, for connection failures and timeouts.
    pub fn tcp_errors(&self) -> &BTreeMap<String, usize> {
        &self.tcp_errors
    }

    /// Wall-clock duration of the run.
    pub fn total_time(&self) -> Duration {
        self.elapsed
    }

    /// Mean latency, or `None` when there were no latency samples.
    pub fn average_time(&self) -> Option<Duration> {
        match self.timings.len() {
            0 => None,
            n => Some(self.timings().sum::<Duration>() / n as u32),
        }
    }

    /// Population standard deviation of latency, or `None` with no samples.
    pub fn standard_deviation(&self) -> Option<Duration> {
        let n = self.timings.len();
        if n == 0 {
            return None;
        }
        let avg = self.average_time()?.as_secs_f64();
        let var = self
            .timings()
            .map(|time| time.as_secs_f64())
            .map(|time| avg - time)
            .map(|val| val * val)
            .sum::<f64>()
            / n as f64;
        Some(Duration::from_secs_f64(var.sqrt()))
    }

    /// Iterator over the raw latency samples.
    pub fn timings(&self) -> impl Iterator<Item = Duration> + '_ {
        self.timings.iter().copied()
    }

    /// Builds a t-digest over the latency samples for percentile queries.
    /// Computing this is not free, so callers querying several percentiles
    /// should build it once and reuse the returned [`Percentiles`].
    pub fn percentiles(&self) -> Percentiles {
        let tdigest = TDigest::new_with_size(100);
        Percentiles(
            tdigest.merge_unsorted(self.timings.iter().map(|dur| dur.as_secs_f64()).collect()),
        )
    }
}

/// A latency distribution that answers percentile queries (built by
/// [`BenchmarkResult::percentiles`]).
pub struct Percentiles(TDigest);

impl Percentiles {
    /// Estimated latency at quantile `q` (e.g. `0.99` for p99).
    pub fn percentile(&self, q: f64) -> Duration {
        Duration::from_secs_f64(self.0.estimate_quantile(q))
    }
}

impl Default for BenchmarkResult {
    fn default() -> Self {
        Self {
            success: Default::default(),
            http_errors: BTreeMap::new(),
            tcp_errors: BTreeMap::new(),
            elapsed: Duration::ZERO,
            min_time: Duration::MAX,
            max_time: Duration::ZERO,
            // No pre-allocation: default() is also the accumulator in Sum/fold,
            // where a large reservation would be pure waste. The per-task
            // vectors grow with amortized O(1) pushes.
            timings: Vec::new(),
        }
    }
}

impl Display for BenchmarkResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seconds = self.elapsed.as_secs_f64();
        writeln!(
            f,
            "Requests:  {} in {:.2}s",
            self.total_request_count(),
            seconds
        )?;
        writeln!(f, "Reqs/sec:  {:.2}", self.requests_per_second())?;

        if self.success > 0 {
            writeln!(f, "Success:   {}", self.success)?;
        }
        if self.http_error_count() > 0 {
            writeln!(f, "HTTP err:  {}", self.http_error_count())?;
            for (status, count) in &self.http_errors {
                writeln!(f, "  {status}: {count}")?;
            }
        }
        if self.tcp_error_count() > 0 {
            writeln!(f, "Conn err:  {}", self.tcp_error_count())?;
            for (kind, count) in &self.tcp_errors {
                writeln!(f, "  {kind}: {count}")?;
            }
        }

        let percentiles = self.percentiles();
        let p99 = percentiles.percentile(0.99).as_secs_f64() * 1000.0;
        let p90 = percentiles.percentile(0.90).as_secs_f64() * 1000.0;
        let p75 = percentiles.percentile(0.75).as_secs_f64() * 1000.0;
        let p50 = percentiles.percentile(0.50).as_secs_f64() * 1000.0;

        writeln!(f, "P99:       {p99:.2}ms")?;
        writeln!(f, "P90:       {p90:.2}ms")?;
        writeln!(f, "P75:       {p75:.2}ms")?;
        writeln!(f, "P50:       {p50:.2}ms")?;
        writeln!(
            f,
            "Min:       {:.2}ms",
            self.min_time.as_secs_f64() * 1000.0
        )?;
        writeln!(
            f,
            "Max:       {:.2}ms",
            self.max_time.as_secs_f64() * 1000.0
        )?;
        Ok(())
    }
}

impl Sum<BenchmarkResult> for BenchmarkResult {
    fn sum<I: Iterator<Item = BenchmarkResult>>(iter: I) -> Self {
        // Delegate to AddAssign so the merge logic lives in one place.
        iter.fold(BenchmarkResult::default(), |mut total, result| {
            total += result;
            total
        })
    }
}

impl AddAssign<BenchmarkResult> for BenchmarkResult {
    fn add_assign(&mut self, mut rhs: BenchmarkResult) {
        self.success += rhs.success;
        for (status, count) in rhs.http_errors {
            *self.http_errors.entry(status).or_insert(0) += count;
        }
        for (kind, count) in rhs.tcp_errors {
            *self.tcp_errors.entry(kind).or_insert(0) += count;
        }
        self.elapsed += rhs.elapsed;
        self.min_time = self.min_time.min(rhs.min_time);
        self.max_time = self.max_time.max(rhs.max_time);
        self.timings.append(&mut rhs.timings);
    }
}

impl Add<BenchmarkResult> for BenchmarkResult {
    type Output = BenchmarkResult;

    fn add(mut self, rhs: BenchmarkResult) -> Self::Output {
        self += rhs;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Builds a result with explicit counts and latency samples.
    fn sample() -> BenchmarkResult {
        let mut r = BenchmarkResult::default();
        r.success = 3;
        r.http_errors.insert(500, 2);
        r.tcp_errors.insert(TIMEOUT_KEY.to_string(), 1);
        r.elapsed = Duration::from_secs(2);
        r.min_time = ms(10);
        r.max_time = ms(50);
        r.timings = vec![ms(10), ms(20), ms(30), ms(40), ms(50)];
        r
    }

    #[test]
    fn counts() {
        let r = sample();
        assert_eq!(r.success_count(), 3);
        assert_eq!(r.http_error_count(), 2);
        assert_eq!(r.tcp_error_count(), 1);
        assert_eq!(r.error_count(), 3);
        // total = responses received (success + http), excludes tcp errors
        assert_eq!(r.total_request_count(), 5);
        // invariant: one timing sample per received response
        assert_eq!(r.timings().count(), r.total_request_count());
    }

    #[test]
    fn requests_per_second_uses_elapsed() {
        let r = sample();
        assert!((r.requests_per_second() - 2.5).abs() < 1e-9); // 5 reqs / 2s
        assert_eq!(BenchmarkResult::default().requests_per_second(), 0.0);
    }

    #[test]
    fn average_and_stdev() {
        let r = sample();
        // mean of 10..50ms = 30ms
        assert!((r.average_time().unwrap().as_secs_f64() - 0.030).abs() < 1e-6);
        assert!(r.standard_deviation().unwrap() > Duration::ZERO);
        assert!(BenchmarkResult::default().average_time().is_none());
        assert!(BenchmarkResult::default().standard_deviation().is_none());
    }

    #[test]
    fn percentiles_are_within_sample_range() {
        let r = sample();
        let p = r.percentiles();
        let p50 = p.percentile(0.50).as_secs_f64();
        let p99 = p.percentile(0.99).as_secs_f64();
        assert!(p50 >= 0.010 && p50 <= 0.050);
        assert!(p99 >= p50);
    }

    #[test]
    fn add_assign_merges_everything() {
        let mut a = sample();
        let mut b = BenchmarkResult::default();
        b.success = 1;
        b.http_errors.insert(500, 1); // same status -> should accumulate
        b.http_errors.insert(404, 4);
        b.tcp_errors.insert("connect".to_string(), 2);
        b.min_time = ms(5);
        b.max_time = ms(70);
        b.timings = vec![ms(5), ms(70)];

        a += b;
        assert_eq!(a.success_count(), 4);
        assert_eq!(a.http_errors()[&500], 3); // 2 + 1
        assert_eq!(a.http_errors()[&404], 4);
        assert_eq!(a.tcp_errors()["connect"], 2);
        assert_eq!(a.min_time, ms(5)); // min of the two
        assert_eq!(a.max_time, ms(70)); // max of the two
        assert_eq!(a.timings().count(), 7); // 5 + 2 samples
    }

    #[test]
    fn sum_equals_repeated_add_assign() {
        let parts = vec![sample(), sample(), sample()];
        let summed: BenchmarkResult = parts.into_iter().sum();
        assert_eq!(summed.success_count(), 9);
        assert_eq!(summed.error_count(), 9);
        assert_eq!(summed.timings().count(), 15);
    }
}
