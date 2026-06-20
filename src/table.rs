//! Rendering of [`BenchmarkResult`]s into terminal tables and JSON reports.
//!
//! Two report families live here. The per-endpoint family
//! ([`endpoint_summary_table`], [`print_endpoint_report`], [`report_json`],
//! [`archive_report`]) is what the local and distributed runs use today. A
//! legacy `default_page`/`total` family ([`results_table`], [`results_json`],
//! [`write_json`]) predates the per-endpoint reporting and is kept for
//! compatibility.
//!
//! In JSON, durations are emitted in milliseconds (floats) for machine
//! consumption; in the terminal they are formatted with millisecond precision.

use std::{io, path::Path, time::Duration};

use prettytable::{Row, Table, format::Alignment, row};

use crate::BenchmarkResult;

/// Builds the main metrics table (transposed: metrics in rows, runs in columns).
/// The "Requests" row stays narrow — `success/total` only. Error detail is
/// intentionally not inlined here; use [`errors_table`] for that.
pub fn results_table(total: &BenchmarkResult, default_page: &BenchmarkResult) -> Table {
    let mut table = Table::new();
    table.add_row(row![
        "", "Requests", "Reqs/sec", "Avg", "Stdev", "Max", "p99", "p95", "p90", "p75", "p50",
    ]);
    for (title, result) in [("default_page", default_page), ("Total", total)] {
        let percentiles = result.percentiles();
        let requests = format!(
            "{}/{}",
            result.success_count(),
            result.total_request_count()
        );
        table.add_row(row![
            title,
            requests,
            format!("{:.0}", result.requests_per_second()),
            format_duration(result.average_time().unwrap_or_default()),
            format_duration(result.standard_deviation().unwrap_or_default()),
            format_duration(result.timings().max().unwrap_or_default()),
            format_duration(percentiles.percentile(0.99)),
            format_duration(percentiles.percentile(0.95)),
            format_duration(percentiles.percentile(0.90)),
            format_duration(percentiles.percentile(0.75)),
            format_duration(percentiles.percentile(0.50)),
        ]);
    }
    transpose(table)
}

/// A readable breakdown of every error kind and its count, or `None` when there
/// were no errors (so the caller can skip printing a header).
pub fn errors_table(result: &BenchmarkResult) -> Option<Table> {
    if result.error_count() == 0 {
        return None;
    }
    let mut table = Table::new();
    table.set_format(*prettytable::format::consts::FORMAT_CLEAN);
    table.add_row(row!["Error", "Count"]);
    for (status, count) in result.http_errors() {
        table.add_row(row![format!("HTTP {status}"), r -> count]);
    }
    for (kind, count) in result.tcp_errors() {
        table.add_row(row![kind, r -> count]);
    }
    Some(table)
}

/// Prints the metrics table, then the error breakdown (if any).
pub fn print_results(total: &BenchmarkResult, default_page: &BenchmarkResult) {
    results_table(total, default_page).printstd();
    if let Some(errors) = errors_table(total) {
        println!("\nErrors:");
        errors.printstd();
    }
}

/// Per-endpoint summary: one row per endpoint (plus a TOTAL row when there is
/// more than one). Columns stay compact so a long endpoint list stays readable.
pub fn endpoint_summary_table(results: &[(String, BenchmarkResult)]) -> Table {
    let mut table = Table::new();
    table.set_format(*prettytable::format::consts::FORMAT_CLEAN);
    table.add_row(row![
        "Endpoint", "Requests", "Reqs/sec", "Avg", "p99", "Errors"
    ]);

    let mut total = BenchmarkResult::default();
    for (label, result) in results {
        total += result.clone();
        add_summary_row(&mut table, label, result);
    }
    if results.len() > 1 {
        add_summary_row(&mut table, "TOTAL", &total);
    }
    table
}

fn add_summary_row(table: &mut Table, label: &str, result: &BenchmarkResult) {
    let percentiles = result.percentiles();
    let requests = format!(
        "{}/{}",
        result.success_count(),
        result.total_request_count()
    );
    table.add_row(row![
        label,
        r -> requests,
        r -> format!("{:.0}", result.requests_per_second()),
        r -> format_duration(result.average_time().unwrap_or_default()),
        r -> format_duration(percentiles.percentile(0.99)),
        r -> result.error_count(),
    ]);
}

/// Prints the per-endpoint summary, then a labeled error breakdown for each
/// endpoint that had errors, so failures are easy to locate.
pub fn print_endpoint_report(results: &[(String, BenchmarkResult)]) {
    endpoint_summary_table(results).printstd();
    for (label, result) in results {
        if let Some(errors) = errors_table(result) {
            println!("\nErrors — {label}:");
            errors.printstd();
        }
    }
}

/// Per-endpoint report as a JSON value, plus an aggregated `total`.
pub fn report_json(results: &[(String, BenchmarkResult)]) -> serde_json::Value {
    let mut total = BenchmarkResult::default();
    let mut endpoints = serde_json::Map::new();
    for (label, result) in results {
        total += result.clone();
        endpoints.insert(label.clone(), result_to_json(result));
    }
    serde_json::json!({
        "endpoints": endpoints,
        "total": result_to_json(&total),
    })
}

/// Like [`report_json`], but embeds the run parameters under `run_params`, the
/// fleet timeline under `timeline`, and the per-endpoint timelines under
/// `endpoint_timeline`, making the archived report fully self-describing.
pub fn report_json_with_params(
    results: &[(String, BenchmarkResult)],
    params: Option<&crate::protocol::RunParams>,
    timeline: &[crate::protocol::TimelineSample],
    endpoint_timeline: &std::collections::BTreeMap<
        String,
        Vec<crate::protocol::EndpointTimelineSample>,
    >,
) -> serde_json::Value {
    let mut value = report_json(results);
    let Some(obj) = value.as_object_mut() else {
        return value;
    };

    if let Some(p) = params {
        obj.insert(
            "run_params".to_string(),
            serde_json::json!({
                "url": p.url,
                "concurrency": p.concurrency,
                "threads": p.threads,
                "duration_secs": p.duration_secs,
                "timeout_secs": p.timeout_secs,
                "drones": p.drones,
            }),
        );
    }

    if !timeline.is_empty() {
        let arr: Vec<serde_json::Value> = timeline
            .iter()
            .map(|s| {
                serde_json::json!({
                    "t_secs": s.t_secs,
                    "success": s.success,
                    "http_error": s.http_error,
                    "tcp_error": s.tcp_error,
                })
            })
            .collect();
        obj.insert("timeline".to_string(), serde_json::Value::Array(arr));
    }

    if !endpoint_timeline.is_empty() {
        let mut map = serde_json::Map::new();
        for (label, samples) in endpoint_timeline {
            let arr: Vec<serde_json::Value> = samples
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "t_secs": s.t_secs,
                        "count": s.count,
                        "errors": s.errors,
                        "avg_ms": s.avg_ms,
                    })
                })
                .collect();
            map.insert(label.clone(), serde_json::Value::Array(arr));
        }
        obj.insert(
            "endpoint_timeline".to_string(),
            serde_json::Value::Object(map),
        );
    }

    value
}

/// Writes the per-endpoint report to a timestamped file under `dir` (created if
/// needed), e.g. `runs/run-1718400000-<run_id>.json`, returning the path.
/// Run parameters and timelines, when supplied, are embedded.
pub fn archive_report(
    dir: impl AsRef<std::path::Path>,
    run_id: &str,
    results: &[(String, BenchmarkResult)],
    params: Option<&crate::protocol::RunParams>,
    timeline: &[crate::protocol::TimelineSample],
    endpoint_timeline: &std::collections::BTreeMap<
        String,
        Vec<crate::protocol::EndpointTimelineSample>,
    >,
) -> io::Result<std::path::PathBuf> {
    let dir = dir.as_ref();
    std::fs::create_dir_all(dir)?;

    let stamp = unix_timestamp();
    // Sanitize the run id so it can't break out of the filename.
    let safe_run = run_id.replace(['/', '\\', ' '], "_");
    let path = dir.join(format!("run-{stamp}-{safe_run}.json"));

    let json = serde_json::to_string_pretty(&report_json_with_params(
        results,
        params,
        timeline,
        endpoint_timeline,
    ))
    .unwrap_or_else(|_| "{}".to_string());
    std::fs::write(&path, json)?;
    Ok(path)
}

/// Seconds since the Unix epoch (avoids pulling in a date crate just for a
/// filename stamp).
fn unix_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Writes the per-endpoint report to a file as pretty-printed JSON.
pub fn write_report_json(
    path: impl AsRef<Path>,
    results: &[(String, BenchmarkResult)],
) -> io::Result<()> {
    let json =
        serde_json::to_string_pretty(&report_json(results)).unwrap_or_else(|_| "{}".to_string());
    std::fs::write(path, json)
}

/// Serializes one result to JSON. Durations are in milliseconds (floats); the
/// per-status and per-kind error detail is preserved.
fn result_to_json(result: &BenchmarkResult) -> serde_json::Value {
    let percentiles = result.percentiles();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;

    let mut http = serde_json::Map::new();
    for (status, count) in result.http_errors() {
        http.insert(status.to_string(), serde_json::Value::from(*count));
    }
    let mut tcp = serde_json::Map::new();
    for (kind, count) in result.tcp_errors() {
        tcp.insert(kind.clone(), serde_json::Value::from(*count));
    }

    serde_json::json!({
        "requests": {
            "success": result.success_count(),
            "total": result.total_request_count(),
            "errors": result.error_count(),
        },
        "reqs_per_second": result.requests_per_second(),
        "elapsed_ms": ms(result.total_time()),
        "latency_ms": {
            "avg": result.average_time().map(ms),
            "stdev": result.standard_deviation().map(ms),
            "min": ms(result.timings().min().unwrap_or_default()),
            "max": ms(result.timings().max().unwrap_or_default()),
            "p50": ms(percentiles.percentile(0.50)),
            "p75": ms(percentiles.percentile(0.75)),
            "p90": ms(percentiles.percentile(0.90)),
            "p95": ms(percentiles.percentile(0.95)),
            "p99": ms(percentiles.percentile(0.99)),
        },
        "errors": {
            "http": http,
            "tcp": tcp,
        }
    })
}

/// Builds the legacy `default_page`/`total` report as a JSON value.
pub fn results_json(total: &BenchmarkResult, default_page: &BenchmarkResult) -> serde_json::Value {
    serde_json::json!({
        "default_page": result_to_json(default_page),
        "total": result_to_json(total),
    })
}

/// The legacy report as a pretty-printed JSON string.
pub fn results_json_string(total: &BenchmarkResult, default_page: &BenchmarkResult) -> String {
    // Serializing a constructed Value effectively never fails; fall back to an
    // empty object rather than panicking on the impossible error.
    serde_json::to_string_pretty(&results_json(total, default_page))
        .unwrap_or_else(|_| "{}".to_string())
}

/// Writes the legacy report to a file as pretty-printed JSON.
pub fn write_json(
    path: impl AsRef<Path>,
    total: &BenchmarkResult,
    default_page: &BenchmarkResult,
) -> io::Result<()> {
    let json = results_json_string(total, default_page);
    std::fs::write(path, json)
}

/// Transposes a row-oriented table into the column-oriented print layout,
/// right-aligning data cells and keeping the header column left-aligned.
fn transpose(table: Table) -> Table {
    let mut print_table = Table::new();
    print_table.set_format(*prettytable::format::consts::FORMAT_CLEAN);
    let rows = table.row_iter().len();
    let cols = table.get_row(0).unwrap().len();
    for col in 0..cols {
        let mut current_row = Row::new(Vec::new());
        for row in 0..rows {
            let mut cell = table.get_row(row).unwrap().get_cell(col).unwrap().clone();
            if row != 0 {
                cell.align(Alignment::RIGHT);
            }
            current_row.add_cell(cell);
        }
        print_table.add_row(current_row);
    }
    print_table
}

fn format_duration(d: Duration) -> String {
    format!("{:.3}ms", d.as_secs_f64() * 1E3)
}
