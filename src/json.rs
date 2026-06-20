use serde::Serialize;
use serde_json::{Value, json};
use zerg::BenchmarkResult;

/// A single benchmark result flattened into the JSON shape the report consumes.
/// All durations are serialized as seconds (f64).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonResult {
    request_count: usize,
    success_count: usize,
    error_count: usize,
    #[serde(rename = "reqsPerSec")]
    reqs_per_second: f64,
    avg: f64,
    stdev: f64,
    max: f64,
    min: f64,
    p99: f64,
    p95: f64,
    p90: f64,
    p75: f64,
    p50: f64,
}

impl From<&BenchmarkResult> for JsonResult {
    #[rustfmt::skip]
    fn from(res: &BenchmarkResult) -> Self {
        // Build the t-digest once; calling percentiles() per quantile would
        // otherwise rebuild it over all latency samples five times.
        let pct = res.percentiles();
        Self {
            request_count:   res.total_request_count(),
            success_count:   res.success_count(),
            error_count:     res.http_error_count() + res.tcp_error_count(),
            reqs_per_second: res.requests_per_second(),
            avg:             res.average_time().map(|d| d.as_secs_f64()).unwrap_or_default(),
            stdev:           res.standard_deviation().map(|d| d.as_secs_f64()).unwrap_or_default(),
            max:             res.timings().max().map(|d| d.as_secs_f64()).unwrap_or_default(),
            min:             res.timings().min().map(|d| d.as_secs_f64()).unwrap_or_default(),
            p99:             pct.percentile(0.99).as_secs_f64(),
            p95:             pct.percentile(0.95).as_secs_f64(),
            p90:             pct.percentile(0.90).as_secs_f64(),
            p75:             pct.percentile(0.75).as_secs_f64(),
            p50:             pct.percentile(0.50).as_secs_f64(),
        }
    }
}

/// Builds the run's JSON report: the fleet `total` plus the `write`
/// (transactions) and `read` (accounts) workloads.
pub fn results_json(
    total: &BenchmarkResult,
    transactions: &BenchmarkResult,
    accounts: &BenchmarkResult,
) -> Value {
    json!({
        "total": JsonResult::from(total),
        "write": JsonResult::from(transactions),
        "read": JsonResult::from(accounts),
    })
}
