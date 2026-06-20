//! Shared execution logic: turn a scenario (HAR content, or a default `GET /`)
//! into per-endpoint benchmark results. Used by both the local mode and the
//! Drone, so the load behaves identically regardless of how it's launched.
//!
//! Telemetry is per-endpoint: each endpoint's swarm gets its own `Progress`,
//! registered in a shared [`ProgressMap`] that an observer (the Drone) samples
//! every second to build the per-endpoint timeline.

use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use crate::http::{Method, Request, Uri};
use crate::progress::ProgressMap;
use crate::{BenchmarkResult, UriExt, empty, har, swarm};

type RunResult = Result<Vec<(String, BenchmarkResult)>, Box<dyn std::error::Error + Send + Sync>>;

/// Runs a scenario without observing telemetry (uses a throwaway progress map).
#[allow(clippy::too_many_arguments)]
pub fn run_scenario(
    url: &str,
    har_content: Option<&str>,
    bearer: Option<&str>,
    concurrency: usize,
    threads: usize,
    duration: Duration,
    timeout: Duration,
) -> RunResult {
    run_scenario_with_progress(
        url,
        har_content,
        bearer,
        concurrency,
        threads,
        duration,
        timeout,
        ProgressMap::new(),
    )
}

/// Runs a scenario, registering one `Progress` per endpoint in `progress` so an
/// observer can sample totals, errors and latency *per endpoint* live. With a
/// HAR, replays its requests grouped by endpoint; otherwise hits `GET /`.
#[allow(clippy::too_many_arguments)]
pub fn run_scenario_with_progress(
    url: &str,
    har_content: Option<&str>,
    bearer: Option<&str>,
    concurrency: usize,
    threads: usize,
    duration: Duration,
    timeout: Duration,
    progress: ProgressMap,
) -> RunResult {
    match har_content {
        Some(content) => run_har(
            url,
            content,
            bearer,
            concurrency,
            threads,
            duration,
            timeout,
            progress,
        ),
        None => {
            let label = "GET /".to_string();
            let p = progress.get_or_create(&label);
            let result = swarm(url)
                .threads(threads)
                .concurrency(concurrency)
                .duration(duration)
                .timeout(timeout)
                .request(|uri| {
                    Request::builder()
                        .uri(uri.with_path("/".to_string()))
                        .method(Method::GET)
                        .body(empty())
                        .unwrap()
                })
                .zerg_with_progress(p)?;
            Ok(vec![(label, result)])
        }
    }
}

/// Replays a HAR: groups entries by endpoint label and runs one swarm per
/// endpoint in parallel, splitting the load evenly across endpoints. Each swarm
/// cycles through its endpoint's captured requests round-robin.
#[allow(clippy::too_many_arguments)]
fn run_har(
    url: &str,
    har_content: &str,
    bearer: Option<&str>,
    concurrency: usize,
    threads: usize,
    duration: Duration,
    timeout: Duration,
    progress: ProgressMap,
) -> RunResult {
    let base: Uri = url.parse()?;
    let mut templates = har::load_har_from_str(har_content, &base)?;

    if templates.is_empty() {
        return Err("HAR has no requests to replay".into());
    }

    // Inject a fresh token over any captured one (captured auth is dropped).
    if let Some(bearer) = bearer {
        for template in &mut templates {
            template.set_header("authorization", bearer);
        }
    }

    let mut groups: BTreeMap<String, Vec<har::RequestTemplate>> = BTreeMap::new();
    for template in templates {
        groups.entry(template.label()).or_default().push(template);
    }

    let endpoint_count = groups.len();
    let per_concurrency = (concurrency / endpoint_count).max(1);
    let per_threads = (threads / endpoint_count).max(1);

    let handles: Vec<_> = groups
        .into_iter()
        .map(|(label, group)| {
            let url = url.to_string();
            let p = progress.get_or_create(&label);
            std::thread::spawn(move || {
                let group = Arc::new(group);
                let counter = AtomicUsize::new(0);

                let result = swarm(&url)
                    .threads(per_threads)
                    .concurrency(per_concurrency)
                    .duration(duration)
                    .timeout(timeout)
                    .request(move |_uri| {
                        let i = counter.fetch_add(1, Ordering::Relaxed) % group.len();
                        group[i].build()
                    })
                    .zerg_with_progress(p);

                (label, result)
            })
        })
        .collect();

    let mut results = Vec::new();
    for handle in handles {
        let (label, result) = handle
            .join()
            .map_err(|_| "endpoint worker thread panicked")?;
        results.push((label, result?));
    }
    Ok(results)
}
